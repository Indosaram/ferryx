//! `ferryx-cli rd mcp [--host <id>]`: dedicated stdio MCP server (`ferryx-rd`, FFmpeg-free).
//!
//! Speaks JSON-RPC 2.0 newline-delimited over stdin/stdout and dispatches every tool call through
//! the running Ferryx daemon's `DaemonRequest::RemoteDesktopAgent` (`remoteDesktopAgentV1`).
//! Every tool accepts an optional `host` argument (paired host id/label/machineId) so one MCP
//! registration can observe and drive both the local desktop and any paired machine.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::sync::OnceLock;

use ferryx_daemon_protocol::protocol::{
    AppAllowlist, RdAgentCropRect, RdAgentInputAction, RdAgentMouseButton, RdAgentOp,
    RdAgentScreenshotFormat, RD_ALLOWED_APPS_ENV,
};
use serde_json::{json, Map, Value};

const PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const MAX_MCP_LINE_BYTES: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum ToolTranslateError {
    InvalidParams(String),
    DriverRequired(String),
}

impl From<String> for ToolTranslateError {
    fn from(message: String) -> Self {
        Self::InvalidParams(message)
    }
}

fn cached_rd_tools_list() -> &'static Value {
    static TOOLS_LIST: OnceLock<Value> = OnceLock::new();
    TOOLS_LIST.get_or_init(|| json!({ "tools": rd_mcp_tool_definitions() }))
}

enum BoundedLine {
    Ok(String),
    TooLarge,
    Eof,
}

fn read_bounded_line<R: BufRead>(reader: &mut R, limit: usize) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    let n = reader
        .take((limit + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > limit {
        // Drain the rest of the oversized line up to the newline so subsequent frames stay aligned.
        if !buf.ends_with(b"\n") {
            let mut discard = Vec::new();
            let _ = reader.read_until(b'\n', &mut discard);
        }
        return Ok(BoundedLine::TooLarge);
    }
    let line = String::from_utf8(buf)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    Ok(BoundedLine::Ok(line))
}

fn host_prop() -> Value {
    json!({
        "type": "string",
        "description": "Optional paired host id, display label, or machine id; omit for the default/local machine."
    })
}

fn schema_with_host(mut props: Map<String, Value>, required: &[&str]) -> Value {
    props.insert("host".to_owned(), host_prop());
    json!({
        "type": "object",
        "properties": Value::Object(props),
        "required": required,
    })
}

fn props(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub fn rd_mcp_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "rd_status",
            "description": "Check remote desktop host status, policy (enabled, allowAgentControl, allowInput, allowClipboard), hostOs, active driver lease, and human handoff state.",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
        json!({
            "name": "rd_get_screen_info",
            "description": "Get remote desktop screen dimensions (physical & logical), DPI scale, multi-monitor list, active_display, host_os, and current cursor position.",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
        json!({
            "name": "rd_take_screenshot",
            "description": "Capture the active remote desktop screen as an image plus a JSON metadata block (frameId, timestampMs, ageMs, width, height, sourceWidth, sourceHeight, scale, activeDisplay, cursor, hostOs). Supports max_edge downscaling, crop zoom, and cursor overlay.",
            "inputSchema": schema_with_host(props(json!({
                "format": { "type": "string", "enum": ["png", "jpeg"], "default": "jpeg" },
                "quality": { "type": "integer", "minimum": 1, "maximum": 100 },
                "max_edge": { "type": "integer", "minimum": 0, "maximum": 3840, "default": 1280 },
                "crop": {
                    "type": "object",
                    "properties": {
                        "x": { "type": "number" },
                        "y": { "type": "number" },
                        "width": { "type": "number" },
                        "height": { "type": "number" },
                        "normalized": { "type": "boolean", "default": false }
                    },
                    "required": ["x", "y", "width", "height"]
                },
                "include_cursor": { "type": "boolean", "default": true }
            })), &[])
        }),
        json!({
            "name": "rd_wait_for_screen_change",
            "description": "Block until a video frame newer than last_frame_id arrives (or timeout_ms elapses).",
            "inputSchema": schema_with_host(props(json!({
                "last_frame_id": { "type": "integer", "minimum": 0 },
                "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 5000 }
            })), &[])
        }),
        json!({
            "name": "rd_switch_display",
            "description": "Switch the active captured display on a multi-monitor host and return updated screen info (requires active driver lease).",
            "inputSchema": schema_with_host(props(json!({
                "display_index": { "type": "integer", "minimum": 0, "maximum": 15 }
            })), &["display_index"])
        }),
        json!({
            "name": "rd_driver_claim",
            "description": "Claim the exclusive remote desktop driver lease (default 30s idle TTL) required before mutating input, clipboard writes, or display switches.",
            "inputSchema": schema_with_host(props(json!({
                "ttl_secs": { "type": "integer", "minimum": 5, "maximum": 300, "default": 30 }
            })), &[])
        }),
        json!({
            "name": "rd_driver_heartbeat",
            "description": "Renew the active remote desktop driver lease.",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
        json!({
            "name": "rd_driver_release",
            "description": "Release all held inputs and give back the remote desktop driver lease.",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
        json!({
            "name": "rd_mouse_move",
            "description": "Move the remote mouse cursor to (x, y).",
            "inputSchema": schema_with_host(props(json!({
                "x": { "type": "number" },
                "y": { "type": "number" },
                "normalized": { "type": "boolean", "default": false }
            })), &["x", "y"])
        }),
        json!({
            "name": "rd_mouse_click",
            "description": "Click at (x, y) on the remote screen (use normalized: true for 0.0-1.0 top-left coordinates).",
            "inputSchema": schema_with_host(props(json!({
                "x": { "type": "number" },
                "y": { "type": "number" },
                "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                "count": { "type": "integer", "minimum": 1, "default": 1 },
                "normalized": { "type": "boolean", "default": false }
            })), &["x", "y"])
        }),
        json!({
            "name": "rd_mouse_down",
            "description": "Press and hold a mouse button.",
            "inputSchema": schema_with_host(props(json!({
                "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
            })), &[])
        }),
        json!({
            "name": "rd_mouse_up",
            "description": "Release a held mouse button.",
            "inputSchema": schema_with_host(props(json!({
                "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" }
            })), &[])
        }),
        json!({
            "name": "rd_mouse_drag",
            "description": "Drag the mouse from (start_x, start_y) to (end_x, end_y) with paced steps.",
            "inputSchema": schema_with_host(props(json!({
                "start_x": { "type": "number" },
                "start_y": { "type": "number" },
                "end_x": { "type": "number" },
                "end_y": { "type": "number" },
                "button": { "type": "string", "enum": ["left", "right", "middle"], "default": "left" },
                "steps": { "type": "integer", "minimum": 1, "default": 10 },
                "duration_ms": { "type": "integer", "minimum": 0, "default": 200 },
                "normalized": { "type": "boolean", "default": false }
            })), &["start_x", "start_y", "end_x", "end_y"])
        }),
        json!({
            "name": "rd_mouse_scroll",
            "description": "Scroll the mouse wheel by (dx, dy), optionally moving to (x, y) first.",
            "inputSchema": schema_with_host(props(json!({
                "dx": { "type": "number", "default": 0.0 },
                "dy": { "type": "number", "default": 0.0 },
                "x": { "type": "number" },
                "y": { "type": "number" },
                "normalized": { "type": "boolean", "default": false }
            })), &["dx", "dy"])
        }),
        json!({
            "name": "rd_key_press",
            "description": "Press and release a single key (e.g. Enter, Escape, Tab, Space, F5) with optional hold_ms.",
            "inputSchema": schema_with_host(props(json!({
                "key": { "type": "string" },
                "hold_ms": { "type": "integer", "minimum": 0, "default": 50 }
            })), &["key"])
        }),
        json!({
            "name": "rd_key_down",
            "description": "Press and hold a key until released by rd_key_up or rd_release_all.",
            "inputSchema": schema_with_host(props(json!({
                "key": { "type": "string" }
            })), &["key"])
        }),
        json!({
            "name": "rd_key_up",
            "description": "Release a held key.",
            "inputSchema": schema_with_host(props(json!({
                "key": { "type": "string" }
            })), &["key"])
        }),
        json!({
            "name": "rd_hotkey",
            "description": "Press a key combination (e.g. [\"Command\", \"Space\"] on macOS, [\"Control\", \"Shift\", \"t\"] on Windows/Linux).",
            "inputSchema": schema_with_host(props(json!({
                "keys": { "type": "array", "items": { "type": "string" } }
            })), &["keys"])
        }),
        json!({
            "name": "rd_type_text",
            "description": "Type text on the remote desktop (supports ASCII, bulk Unicode/CJK, and paste_mode for long or multi-line text).",
            "inputSchema": schema_with_host(props(json!({
                "text": { "type": "string" },
                "delay_ms": { "type": "integer", "minimum": 0, "default": 20 },
                "paste_mode": { "type": "boolean", "default": false }
            })), &["text"])
        }),
        json!({
            "name": "rd_release_all",
            "description": "Emergency release for all held keys and mouse buttons.",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
        json!({
            "name": "rd_clipboard_read",
            "description": "Read non-concealed text from the remote host clipboard (when allowClipboard is enabled).",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
        json!({
            "name": "rd_clipboard_write",
            "description": "Write UTF-8 text to the remote host clipboard (when allowClipboard is enabled; requires active driver lease).",
            "inputSchema": schema_with_host(props(json!({
                "text": { "type": "string" }
            })), &["text"])
        }),
        json!({
            "name": "rd_request_help",
            "description": "Pause agent desktop control and ask the owner to step in (for 2FA, CAPTCHA, OS password/TCC/UAC prompts, or destructive confirmations).",
            "inputSchema": schema_with_host(props(json!({
                "reason": { "type": "string" }
            })), &["reason"])
        }),
        json!({
            "name": "rd_handoff_status",
            "description": "Check whether a pending human handoff has been completed or cancelled by the owner.",
            "inputSchema": schema_with_host(Map::new(), &[])
        }),
    ]
}

fn parse_button(val: Option<&Value>) -> Result<RdAgentMouseButton, String> {
    match val {
        None | Some(Value::Null) => Ok(RdAgentMouseButton::Left),
        Some(Value::String(s)) => match s.to_ascii_lowercase().as_str() {
            "left" => Ok(RdAgentMouseButton::Left),
            "right" => Ok(RdAgentMouseButton::Right),
            "middle" => Ok(RdAgentMouseButton::Middle),
            other => Err(format!("invalid button `{other}`")),
        },
        _ => Err("button must be a string".into()),
    }
}

fn req_f32(args: &Map<String, Value>, key: &str) -> Result<f32, String> {
    let v = args
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("missing required numeric argument `{key}`"))? as f32;
    if !v.is_finite() {
        return Err(format!("`{key}` must be finite"));
    }
    Ok(v)
}

fn opt_f32(args: &Map<String, Value>, key: &str) -> Result<Option<f32>, String> {
    let Some(raw) = args.get(key).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let v = raw
        .as_f64()
        .ok_or_else(|| format!("`{key}` must be a finite number"))? as f32;
    if !v.is_finite() {
        return Err(format!("`{key}` must be finite"));
    }
    Ok(Some(v))
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing required string argument `{key}`"))
}

fn translate_tool_call(
    name: &str,
    args: &Map<String, Value>,
    lease_token: Option<String>,
) -> Result<RdAgentOp, ToolTranslateError> {
    match name {
        "rd_status" => Ok(RdAgentOp::Status),
        "rd_get_screen_info" => Ok(RdAgentOp::ScreenInfo),
        "rd_handoff_status" => Ok(RdAgentOp::HandoffStatus),
        "rd_clipboard_read" => Ok(RdAgentOp::ClipboardRead),
        "rd_driver_claim" => Ok(RdAgentOp::DriverClaim {
            ttl_secs: args.get("ttl_secs").and_then(Value::as_u64),
        }),
        "rd_driver_heartbeat" => Ok(RdAgentOp::DriverHeartbeat {
            lease_token: lease_token.ok_or_else(|| {
                ToolTranslateError::DriverRequired(
                    "no active driver lease for this host; call rd_driver_claim first".to_string(),
                )
            })?,
        }),
        "rd_driver_release" => Ok(RdAgentOp::DriverRelease {
            lease_token: lease_token.ok_or_else(|| {
                ToolTranslateError::DriverRequired(
                    "no active driver lease for this host; call rd_driver_claim first".to_string(),
                )
            })?,
        }),
        "rd_take_screenshot" => {
            let format = match args.get("format").and_then(Value::as_str) {
                None | Some("jpeg") => RdAgentScreenshotFormat::Jpeg,
                Some("png") => RdAgentScreenshotFormat::Png,
                Some(other) => return Err(format!("invalid format `{other}`").into()),
            };
            let quality = args
                .get("quality")
                .and_then(Value::as_u64)
                .map(|v| v.clamp(1, 100) as u8);
            let max_edge = args
                .get("max_edge")
                .and_then(Value::as_u64)
                .map(|v| v.min(3840) as u32);
            let crop = match args.get("crop") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    serde_json::from_value::<RdAgentCropRect>(v.clone())
                        .map_err(|e| format!("invalid crop: {e}"))?,
                ),
            };
            let include_cursor = args
                .get("include_cursor")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(RdAgentOp::Screenshot {
                format,
                quality,
                max_edge,
                crop,
                include_cursor,
            })
        }
        "rd_wait_for_screen_change" => Ok(RdAgentOp::WaitScreenChange {
            last_frame_id: args.get("last_frame_id").and_then(Value::as_u64),
            timeout_ms: args.get("timeout_ms").and_then(Value::as_u64),
        }),
        "rd_switch_display" => {
            let idx = args
                .get("display_index")
                .and_then(Value::as_u64)
                .and_then(|v| u8::try_from(v).ok())
                .filter(|v| *v <= 15)
                .ok_or_else(|| "display_index must be an integer 0..=15".to_string())?;
            Ok(RdAgentOp::SwitchDisplay {
                display_index: idx,
                lease_token,
            })
        }
        "rd_clipboard_write" => Ok(RdAgentOp::ClipboardWrite {
            text: req_str(args, "text")?.to_owned(),
            lease_token,
        }),
        "rd_request_help" => Ok(RdAgentOp::RequestHelp {
            reason: req_str(args, "reason")?.to_owned(),
            lease_token,
        }),
        "rd_release_all" => Ok(RdAgentOp::ReleaseAll { lease_token }),
        "rd_mouse_move" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::MouseMove {
                x: req_f32(args, "x")?,
                y: req_f32(args, "y")?,
                normalized: args
                    .get("normalized")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            lease_token,
        }),
        "rd_mouse_click" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::Click {
                x: req_f32(args, "x")?,
                y: req_f32(args, "y")?,
                button: parse_button(args.get("button"))?,
                count: args
                    .get("count")
                    .and_then(Value::as_u64)
                    .map(|v| v.clamp(1, 10) as u32)
                    .unwrap_or(1),
                normalized: args
                    .get("normalized")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            lease_token,
        }),
        "rd_mouse_down" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::MouseDown {
                button: parse_button(args.get("button"))?,
            },
            lease_token,
        }),
        "rd_mouse_up" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::MouseUp {
                button: parse_button(args.get("button"))?,
            },
            lease_token,
        }),
        "rd_mouse_drag" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::Drag {
                start_x: req_f32(args, "start_x")?,
                start_y: req_f32(args, "start_y")?,
                end_x: req_f32(args, "end_x")?,
                end_y: req_f32(args, "end_y")?,
                button: parse_button(args.get("button"))?,
                steps: args
                    .get("steps")
                    .and_then(Value::as_u64)
                    .map(|v| v.clamp(1, 200) as u32)
                    .unwrap_or(10),
                duration_ms: args
                    .get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(200),
                normalized: args
                    .get("normalized")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            lease_token,
        }),
        "rd_mouse_scroll" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::Scroll {
                dx: req_f32(args, "dx")?,
                dy: req_f32(args, "dy")?,
                x: opt_f32(args, "x")?,
                y: opt_f32(args, "y")?,
                normalized: args
                    .get("normalized")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            lease_token,
        }),
        "rd_key_press" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::KeyPress {
                key: req_str(args, "key")?.to_owned(),
                hold_ms: args.get("hold_ms").and_then(Value::as_u64).unwrap_or(50),
            },
            lease_token,
        }),
        "rd_key_down" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::KeyDown {
                key: req_str(args, "key")?.to_owned(),
            },
            lease_token,
        }),
        "rd_key_up" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::KeyUp {
                key: req_str(args, "key")?.to_owned(),
            },
            lease_token,
        }),
        "rd_hotkey" => {
            let keys: Vec<String> = args
                .get("keys")
                .and_then(Value::as_array)
                .ok_or_else(|| "missing required array argument `keys`".to_string())?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| "keys elements must be strings".to_string())
                })
                .collect::<Result<Vec<_>, _>>()?;
            if keys.is_empty() {
                return Err("keys must not be empty".to_string().into());
            }
            Ok(RdAgentOp::Action {
                action: RdAgentInputAction::Hotkey { keys },
                lease_token,
            })
        }
        "rd_type_text" => Ok(RdAgentOp::Action {
            action: RdAgentInputAction::TypeText {
                text: req_str(args, "text")?.to_owned(),
                delay_ms: args.get("delay_ms").and_then(Value::as_u64).unwrap_or(20),
                paste_mode: args
                    .get("paste_mode")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
            lease_token,
        }),
        other => Err(format!("unknown tool `{other}`").into()),
    }
}

fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

/// The result of a failed tool call. A structured agent failure (`reason`, `next`, `applied`) is
/// in `data`, and again as a second text item because MCP clients show a model only the content.
fn tool_error(code: &str, message: &str, details: Option<&Value>) -> Value {
    let payload = json!({ "ok": false, "code": code, "message": message });
    let mut result = json!({
        "content": [{ "type": "text", "text": payload.to_string() }],
        "isError": true
    });
    if let Some(details) = details.filter(|details| details["reason"].is_string()) {
        let data: Map<String, Value> = ["reason", "next", "applied"]
            .into_iter()
            .filter_map(|key| Some((key.to_owned(), details.get(key)?.clone())))
            .collect();
        let data = Value::Object(data);
        result["content"] = json!([
            { "type": "text", "text": payload.to_string() },
            { "type": "text", "text": data.to_string() }
        ]);
        result["data"] = data;
    }
    result
}

fn canonical_host_key(
    rt: &tokio::runtime::Runtime,
    client: &crate::daemon::DaemonClient,
    cache: &mut HashMap<String, String>,
    host: Option<&str>,
) -> Option<String> {
    let raw = host?;
    let lookup = raw.to_ascii_lowercase();
    if let Some(hit) = cache.get(&lookup) {
        return Some(hit.clone());
    }
    if let Ok(hosts) = rt.block_on(client.paired_host_list()) {
        for entry in hosts {
            let id = entry.host_id;
            cache.insert(id.to_ascii_lowercase(), id.clone());
            if !entry.machine_id.is_empty() {
                cache.insert(entry.machine_id.to_ascii_lowercase(), id.clone());
            }
            if !entry.display_label.is_empty() {
                cache.insert(entry.display_label.to_ascii_lowercase(), id.clone());
            }
        }
        if let Some(hit) = cache.get(&lookup) {
            return Some(hit.clone());
        }
    }
    Some(lookup)
}

/// Resolves the effective RD per-app allowlist by combining ambient `FERRYX_RD_ALLOWED_APPS`
/// with explicit CLI `--app` entries.
///
/// Narrow-only invariant: CLI `--app` may restrict an ambient policy but may NEVER widen or
/// override it. If both ambient and CLI `--app` are non-empty, every requested CLI entry must
/// already be permitted by the ambient allowlist and their intersection must be non-empty;
/// otherwise this fails closed.
pub(crate) fn resolve_effective_rd_allowed_apps(
    ambient_env: Option<&str>,
    cli_allowed_apps: &[String],
) -> Result<AppAllowlist, String> {
    let ambient = crate::cli::rd::parse_rd_allowed_apps_env(ambient_env)
        .map_err(|err| format!("invalid {RD_ALLOWED_APPS_ENV}: {err}"))?;
    let requested = AppAllowlist::parse(cli_allowed_apps)
        .map_err(|err| format!("invalid --app allowlist: {err}"))?;
    if ambient.is_empty() {
        return Ok(requested);
    }
    if requested.is_empty() {
        return Ok(ambient);
    }
    let mut disallowed = Vec::new();
    let mut narrowed = Vec::new();
    for entry in requested.entries() {
        if ambient.matches_identifier(entry) {
            narrowed.push(entry.clone());
        } else {
            disallowed.push(entry.clone());
        }
    }
    if !disallowed.is_empty() {
        return Err(format!(
            "refused --app [{}]: exceeds ambient {RD_ALLOWED_APPS_ENV} policy [{}]",
            disallowed.join(", "),
            ambient.entries().join(", ")
        ));
    }
    if narrowed.is_empty() {
        return Err(format!(
            "refused --app: empty intersection with ambient {RD_ALLOWED_APPS_ENV} policy [{}]",
            ambient.entries().join(", ")
        ));
    }
    AppAllowlist::parse(narrowed)
}

pub fn run_rd_mcp_stdio(default_host: Option<String>, cli_allowed_apps: Vec<String>) -> i32 {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("ferryx-rd mcp runtime init failed: {err}");
            return 1;
        }
    };

    let controller_id = format!("mcp-{}", uuid::Uuid::new_v4());
    let controller_label = "ferryx-rd-mcp".to_owned();
    let allowed_apps = match resolve_effective_rd_allowed_apps(
        std::env::var(RD_ALLOWED_APPS_ENV).ok().as_deref(),
        &cli_allowed_apps,
    ) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("ferryx-rd mcp {err}");
            return 2;
        }
    };
    let client =
        crate::daemon::DaemonClient::existing_only(crate::daemon::daemon_restart_wait_from_env());
    let mut leases: HashMap<Option<String>, String> = HashMap::new();
    let mut host_aliases: HashMap<String, String> = HashMap::new();

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut stdout = std::io::stdout();

    loop {
        let line = match read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES) {
            Ok(BoundedLine::Ok(line)) => line,
            Ok(BoundedLine::TooLarge) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    rpc_error(
                        Value::Null,
                        INVALID_REQUEST,
                        "JSON-RPC message exceeds 1 MiB limit",
                    )
                );
                let _ = stdout.flush();
                continue;
            }
            Ok(BoundedLine::Eof) | Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                let _ = writeln!(
                    stdout,
                    "{}",
                    rpc_error(Value::Null, PARSE_ERROR, err.to_string())
                );
                let _ = stdout.flush();
                continue;
            }
        };
        let Some(id) = req.get("id").cloned() else {
            // JSON-RPC notification; no reply.
            continue;
        };
        if !req.is_object() || req["jsonrpc"] != "2.0" || !req["method"].is_string() {
            let _ = writeln!(
                stdout,
                "{}",
                rpc_error(id, INVALID_REQUEST, "invalid JSON-RPC request")
            );
            let _ = stdout.flush();
            continue;
        }
        let method = req["method"].as_str().unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        let reply = match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                let version = requested
                    .filter(|v| PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": {
                            "name": "ferryx-rd",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                })
            }
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": cached_rd_tools_list().clone()
            }),
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    let _ = writeln!(
                        stdout,
                        "{}",
                        rpc_error(id, INVALID_PARAMS, "missing tool name")
                    );
                    let _ = stdout.flush();
                    continue;
                };
                let args = params
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let target_host = args
                    .get("host")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| default_host.clone());
                let lease_key =
                    canonical_host_key(&rt, &client, &mut host_aliases, target_host.as_deref());
                let lease_token = leases.get(&lease_key).cloned();
                let op = match translate_tool_call(tool_name, &args, lease_token) {
                    Ok(op) => op,
                    Err(ToolTranslateError::InvalidParams(msg)) => {
                        let _ = writeln!(stdout, "{}", rpc_error(id, INVALID_PARAMS, msg));
                        let _ = stdout.flush();
                        continue;
                    }
                    Err(ToolTranslateError::DriverRequired(msg)) => {
                        let reply = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": tool_error("RD_DRIVER_REQUIRED", &msg, None)
                        });
                        let _ = writeln!(stdout, "{reply}");
                        let _ = stdout.flush();
                        continue;
                    }
                };
                let is_status = matches!(op, RdAgentOp::Status);
                let is_screenshot = matches!(op, RdAgentOp::Screenshot { .. });
                let is_claim = matches!(op, RdAgentOp::DriverClaim { .. });
                let is_release = matches!(op, RdAgentOp::DriverRelease { .. });

                if let Err(refusal) = crate::cli::rd::enforce_rd_op_allowlist(
                    &allowed_apps,
                    target_host.as_deref(),
                    &op,
                    crate::cli::rd::detect_local_frontmost_app,
                ) {
                    let payload = json!({
                        "ok": false,
                        "code": refusal.code,
                        "message": refusal.message,
                        "allowedApps": refusal.allowed_apps,
                        "focusedApp": refusal.focused_app,
                    });
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": payload.to_string() }],
                            "isError": true
                        }
                    });
                    let _ = writeln!(stdout, "{reply}");
                    let _ = stdout.flush();
                    continue;
                }

                match rt.block_on(client.remote_desktop_agent(
                    target_host.clone(),
                    controller_id.clone(),
                    controller_label.clone(),
                    op,
                )) {
                    Ok(mut value) => {
                        if is_status && !allowed_apps.is_empty() {
                            if let Some(obj) = value.as_object_mut() {
                                obj.insert(
                                    "allowedApps".to_owned(),
                                    json!(allowed_apps.entries()),
                                );
                            }
                        }
                        if is_claim {
                            if let Some(tok) = value.get("leaseToken").and_then(Value::as_str) {
                                leases.insert(lease_key.clone(), tok.to_owned());
                            }
                        } else if is_release {
                            leases.remove(&lease_key);
                        }

                        let content = if is_screenshot {
                            let data = value
                                .get("base64")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let mime = value
                                .get("mimeType")
                                .and_then(Value::as_str)
                                .unwrap_or("image/jpeg")
                                .to_owned();
                            if let Some(obj) = value.as_object_mut() {
                                obj.remove("base64");
                            }
                            json!([
                                { "type": "image", "data": data, "mimeType": mime },
                                { "type": "text", "text": value.to_string() }
                            ])
                        } else {
                            json!([{ "type": "text", "text": value.to_string() }])
                        };
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "content": content, "isError": false }
                        })
                    }
                    Err(err) => {
                        let code = err.code.to_string();
                        if matches!(code.as_str(), "RD_DRIVER_EXPIRED" | "RD_DRIVER_REQUIRED") {
                            leases.remove(&lease_key);
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": tool_error(&code, &err.message, err.details.as_ref())
                        })
                    }
                }
            }
            _ => rpc_error(id, METHOD_NOT_FOUND, format!("unknown method `{method}`")),
        };

        if writeln!(stdout, "{reply}").is_err() || stdout.flush().is_err() {
            break;
        }
    }

    // Best-effort cleanup on EOF: release held inputs and drop all claimed driver leases.
    for (host, lease_token) in leases {
        let _ = rt.block_on(client.remote_desktop_agent(
            host.clone(),
            controller_id.clone(),
            controller_label.clone(),
            RdAgentOp::ReleaseAll {
                lease_token: Some(lease_token.clone()),
            },
        ));
        let _ = rt.block_on(client.remote_desktop_agent(
            host,
            controller_id.clone(),
            controller_label.clone(),
            RdAgentOp::DriverRelease { lease_token },
        ));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rd_mcp_tool_list_includes_all_core_tools_with_host_param() {
        let defs = rd_mcp_tool_definitions();
        assert_eq!(defs.len(), 24);
        for def in &defs {
            let props = def["inputSchema"]["properties"].as_object().unwrap();
            assert!(
                props.contains_key("host"),
                "tool missing host prop: {}",
                def["name"]
            );
        }
    }

    #[test]
    fn rd_mcp_bounds_stdin_and_classifies_driver_required_and_invalid_scroll_coords() {
        let err = translate_tool_call("rd_driver_heartbeat", &Map::new(), None).unwrap_err();
        assert!(matches!(err, ToolTranslateError::DriverRequired(_)));
        let err = translate_tool_call("rd_driver_release", &Map::new(), None).unwrap_err();
        assert!(matches!(err, ToolTranslateError::DriverRequired(_)));

        let mut scroll_args = Map::new();
        scroll_args.insert("dx".into(), json!(0.0));
        scroll_args.insert("dy".into(), json!(1.0));
        scroll_args.insert("x".into(), json!("not-a-number"));
        let err = translate_tool_call("rd_mouse_scroll", &scroll_args, None).unwrap_err();
        assert!(matches!(err, ToolTranslateError::InvalidParams(_)));

        let mut input = std::io::Cursor::new(b"1234567890\nok\n".to_vec());
        assert!(matches!(
            read_bounded_line(&mut input, 5).unwrap(),
            BoundedLine::TooLarge
        ));
        assert!(matches!(
            read_bounded_line(&mut input, 5).unwrap(),
            BoundedLine::Ok(ref line) if line == "ok\n"
        ));
    }

    #[test]
    fn tool_error_carries_the_structured_failure() {
        let data = json!({
            "reason": "backend_error",
            "next": ["rd_release_all", "rd_get_screen_info"],
            "applied": 4
        });
        let result = tool_error("RD_INPUT_FAILED", "I/O failed", Some(&data));
        assert_eq!(result["isError"], true);
        assert_eq!(result["data"], data);
        let text = |index: usize| -> Value {
            serde_json::from_str(result["content"][index]["text"].as_str().unwrap()).unwrap()
        };
        assert_eq!(
            text(0),
            json!({ "ok": false, "code": "RD_INPUT_FAILED", "message": "I/O failed" })
        );
        assert_eq!(text(1), data);

        let without_applied = json!({ "reason": "unknown_key", "next": ["rd_type_text"] });
        let result = tool_error("INVALID_REQUEST", "unknown key", Some(&without_applied));
        assert_eq!(result["data"], without_applied);
    }

    #[test]
    fn tool_error_without_a_structured_failure_has_no_data() {
        for details in [None, Some(json!({ "candidates": ["air"] }))] {
            let result = tool_error("AMBIGUOUS_HOST", "two hosts match", details.as_ref());
            assert_eq!(result["isError"], true);
            assert!(result.get("data").is_none());
            assert_eq!(result["content"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn cached_rd_tools_list_matches_fresh_definitions() {
        let cached = cached_rd_tools_list();
        assert_eq!(*cached, json!({ "tools": rd_mcp_tool_definitions() }));
        assert_eq!(cached["tools"].as_array().unwrap().len(), 24);
    }

    #[test]
    fn rd_mcp_allowlist_never_trusts_tool_args_and_fails_closed_on_remote_and_unknown_focus() {
        use ferryx_daemon_protocol::protocol::{
            AppAllowlist, RdFocusedApp, RD_APP_NOT_ALLOWED_CODE,
        };

        let allowlist = AppAllowlist::parse(["Safari"]).unwrap();
        let mut spoofed_args = Map::new();
        spoofed_args.insert("x".into(), json!(0.5));
        spoofed_args.insert("y".into(), json!(0.5));
        spoofed_args.insert("focusedApp".into(), json!({ "name": "Safari" }));
        let click_op = translate_tool_call("rd_mouse_click", &spoofed_args, None).unwrap();

        // Even though args included a spoofed focusedApp="Safari", enforcement uses OS focus only.
        assert_eq!(
            crate::cli::rd::enforce_rd_op_allowlist(&allowlist, None, &click_op, || Some(
                RdFocusedApp::from_name("Terminal")
            ))
            .unwrap_err()
            .code,
            RD_APP_NOT_ALLOWED_CODE
        );
        assert_eq!(
            crate::cli::rd::enforce_rd_op_allowlist(&allowlist, None, &click_op, || None)
                .unwrap_err()
                .code,
            RD_APP_NOT_ALLOWED_CODE
        );
        // Remote host refuses gated ops fail-closed.
        assert_eq!(
            crate::cli::rd::enforce_rd_op_allowlist(
                &allowlist,
                Some("paired-win"),
                &click_op,
                || Some(RdFocusedApp::from_name("Safari"))
            )
            .unwrap_err()
            .code,
            RD_APP_NOT_ALLOWED_CODE
        );
        // ClipboardRead and SwitchDisplay are gated too.
        let clip_read = translate_tool_call("rd_clipboard_read", &Map::new(), None).unwrap();
        assert_eq!(
            crate::cli::rd::enforce_rd_op_allowlist(&allowlist, None, &clip_read, || None)
                .unwrap_err()
                .code,
            RD_APP_NOT_ALLOWED_CODE
        );
        let mut switch_args = Map::new();
        switch_args.insert("display_index".into(), json!(1));
        let switch_op = translate_tool_call("rd_switch_display", &switch_args, None).unwrap();
        assert_eq!(
            crate::cli::rd::enforce_rd_op_allowlist(&allowlist, None, &switch_op, || None)
                .unwrap_err()
                .code,
            RD_APP_NOT_ALLOWED_CODE
        );
    }

    #[test]
    fn resolve_effective_rd_allowed_apps_is_narrow_only_and_fails_closed_on_widening() {
        // Neither ambient nor CLI -> unrestricted.
        assert!(resolve_effective_rd_allowed_apps(None, &[])
            .unwrap()
            .is_empty());

        // CLI only -> uses CLI list.
        assert_eq!(
            resolve_effective_rd_allowed_apps(None, &["Safari".into()])
                .unwrap()
                .entries(),
            &["safari".to_owned()]
        );

        // Ambient only -> preserves ambient list.
        assert_eq!(
            resolve_effective_rd_allowed_apps(Some(r#"["Safari","Terminal"]"#), &[])
                .unwrap()
                .entries(),
            &["safari".to_owned(), "terminal".to_owned()]
        );

        // Narrowing subset of ambient -> allowed and narrowed.
        assert_eq!(
            resolve_effective_rd_allowed_apps(
                Some(r#"["Safari","com.apple.Terminal"]"#),
                &["safari".into()],
            )
            .unwrap()
            .entries(),
            &["safari".to_owned()]
        );

        // Attempting to widen ambient policy with an extra app -> refused fail-closed.
        let widen = resolve_effective_rd_allowed_apps(
            Some(r#"["Safari"]"#),
            &["Safari".into(), "Finder".into()],
        )
        .expect_err("widening ambient allowlist must fail closed");
        assert!(widen.contains("exceeds ambient"), "{widen}");

        // Disjoint CLI --app (empty intersection) -> refused fail-closed.
        let disjoint = resolve_effective_rd_allowed_apps(Some(r#"["Safari"]"#), &["Finder".into()])
            .expect_err("disjoint --app must fail closed");
        assert!(disjoint.contains("exceeds ambient"), "{disjoint}");

        // Invalid ambient env fails closed even when CLI --app is valid.
        assert!(
            resolve_effective_rd_allowed_apps(Some(r#"["*"]"#), &["Safari".into()]).is_err()
        );
    }
}
