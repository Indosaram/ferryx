use crate::{
    agent_error::{AgentErrorReason, AgentFailure, AgentSurface},
    agent_input::{
        convert_agent_action_to_steps, encode_nv12_screenshot_with_options, AgentAction, CropRect,
        InputStateTracker, InputStep, ScreenshotFormat, ScreenshotOptions,
    },
    agent_server::{
        execute_agent_actions_async, ActionDispatchError, AgentServerBackend, PartialSendError,
    },
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Deserialize)]
struct Call {
    name: String,
    #[serde(default = "empty_arguments")]
    arguments: serde_json::Map<String, Value>,
}
fn empty_arguments() -> serde_json::Map<String, Value> {
    serde_json::Map::new()
}

fn error(id: Value, code: i32, failure: &AgentFailure) -> String {
    json!({"jsonrpc":"2.0","id":id,"error":{
        "code":code,"message":failure.message,"data":failure.body(AgentSurface::Mcp),
    }})
    .to_string()
}

fn invalid(id: Value, code: i32, message: impl ToString) -> String {
    let failure = AgentFailure::new(AgentErrorReason::InvalidRequest, message.to_string());
    error(id, code, &failure)
}

/// The result of a tool call that failed while running. The structured part is in `data`, and
/// again as a second text item because MCP clients show a model only the content.
fn tool_error(failure: &AgentFailure) -> Value {
    let body = json!(failure.body(AgentSurface::Mcp));
    json!({
        "content":[
            {"type":"text","text":failure.message},
            {"type":"text","text":body.to_string()},
        ],
        "data":body,
        "isError":true,
    })
}

pub(super) fn release(
    backend: &dyn AgentServerBackend,
    tracker: &mut InputStateTracker,
    pos: (f32, f32),
) -> Result<usize, String> {
    let events = tracker.release_all(pos.0, pos.1);
    let count = events.len();
    let mut errors = Vec::new();
    for event in events {
        if let Err(err) = backend.send_input_event(event) {
            errors.push(err);
        }
    }
    if errors.is_empty() {
        Ok(count)
    } else {
        Err(errors.join("; "))
    }
}

/// Single non-blocking probe for a newer frame than `last_frame_id`.
fn poll_screen_change(
    backend: &dyn AgentServerBackend,
    last_frame_id: Option<u64>,
) -> Option<Value> {
    let meta = backend.get_latest_frame_metadata()?;
    if last_frame_id.is_some_and(|id| meta.frame_id == id) {
        return None;
    }
    Some(json!([{"type":"text","text":json!({
        "changed": true,
        "frame_id": meta.frame_id,
        "timestamp_ms": meta.timestamp_ms,
        "age_ms": meta.age_ms,
    }).to_string()}]))
}

fn screen_change_timeout(last_frame_id: Option<u64>) -> Value {
    json!([{"type":"text","text":json!({
        "changed": false,
        "timeout": true,
        "frame_id": last_frame_id.unwrap_or(0),
    }).to_string()}])
}

const SCREEN_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

/// Cancellation-aware screen-change wait using `frame_changed_notify` when available.
async fn wait_for_screen_change_async(
    backend: &dyn AgentServerBackend,
    last_frame_id: Option<u64>,
    timeout_ms: u64,
) -> Result<Value, AgentFailure> {
    let start = tokio::time::Instant::now();
    let timeout = std::time::Duration::from_millis(timeout_ms);
    let notify = backend.frame_changed_notify();
    loop {
        if !backend.is_session_alive() {
            return Err(AgentFailure::session_closed());
        }
        if let Some(ref notify) = notify {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(changed) = poll_screen_change(backend, last_frame_id) {
                return Ok(changed);
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Ok(screen_change_timeout(last_frame_id));
            }
            let remaining = timeout.saturating_sub(elapsed);
            let _ = tokio::time::timeout(
                remaining.min(std::time::Duration::from_millis(250)),
                notified,
            )
            .await;
        } else {
            if let Some(changed) = poll_screen_change(backend, last_frame_id) {
                return Ok(changed);
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                return Ok(screen_change_timeout(last_frame_id));
            }
            let remaining = timeout.saturating_sub(elapsed);
            tokio::time::sleep(SCREEN_POLL_INTERVAL.min(remaining)).await;
        }
    }
}

fn action_tag(name: &str) -> Option<&'static str> {
    match name {
        "remote_mouse_click" => Some("click"),
        "remote_mouse_move" => Some("mouse_move"),
        "remote_mouse_down" => Some("mouse_down"),
        "remote_mouse_up" => Some("mouse_up"),
        "remote_mouse_drag" => Some("drag"),
        "remote_mouse_scroll" => Some("scroll"),
        "remote_key_press" => Some("key_press"),
        "remote_key_down" => Some("key_down"),
        "remote_key_up" => Some("key_up"),
        "remote_hotkey" => Some("hotkey"),
        "remote_type_text" => Some("type_text"),
        _ => None,
    }
}

fn parse_screenshot_options(
    arguments: &serde_json::Map<String, Value>,
) -> Result<ScreenshotOptions, String> {
    let format = match arguments.get("format") {
        None | Some(Value::Null) => ScreenshotFormat::Png,
        Some(Value::String(s)) if s == "png" => ScreenshotFormat::Png,
        Some(Value::String(s)) if s == "jpeg" => ScreenshotFormat::Jpeg,
        _ => return Err("Invalid screenshot format".into()),
    };
    let quality = match arguments.get("quality") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let q = v
                .as_u64()
                .ok_or_else(|| "quality must be an integer in 1..=100".to_string())?;
            if !(1..=100).contains(&q) {
                return Err("quality must be an integer in 1..=100".into());
            }
            Some(q as u8)
        }
    };
    let max_edge = match arguments.get("max_edge") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let edge = v
                .as_u64()
                .ok_or_else(|| "max_edge must be a non-negative integer".to_string())?;
            if edge > 3840 {
                return Err("max_edge must be <= 3840".into());
            }
            (edge > 0).then_some(edge as u32)
        }
    };
    let crop = match arguments.get("crop") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            serde_json::from_value::<CropRect>(v.clone())
                .map_err(|err| format!("invalid crop: {err}"))?,
        ),
    };
    let include_cursor = match arguments.get("include_cursor") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("include_cursor must be a boolean".into()),
    };
    Ok(ScreenshotOptions {
        format,
        quality,
        max_edge,
        crop,
        include_cursor,
    })
}

fn parse_wait_for_screen_change(msg: &str) -> Option<(Value, Option<u64>, u64)> {
    let req: Value = serde_json::from_str(msg).ok()?;
    if !req.is_object() || req["jsonrpc"] != "2.0" || req["method"] != "tools/call" {
        return None;
    }
    let id = req.get("id")?.clone();
    if !(id.is_string() || id.is_number()) {
        return None;
    }
    let params = req.get("params")?;
    if !params.is_object() || params.get("name")? != "remote_wait_for_screen_change" {
        return None;
    }
    let arguments = match params.get("arguments") {
        None => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return None,
    };
    let last_frame_id = arguments.get("last_frame_id").and_then(Value::as_u64);
    let timeout_ms = arguments
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(5000)
        .min(30000);
    Some((id, last_frame_id, timeout_ms))
}

fn parse_async_input_call(msg: &str) -> Option<(Value, String, AgentAction)> {
    let req: Value = serde_json::from_str(msg).ok()?;
    if !req.is_object() || req["jsonrpc"] != "2.0" || req["method"] != "tools/call" {
        return None;
    }
    let id = req.get("id")?.clone();
    if !(id.is_string() || id.is_number()) {
        return None;
    }
    let params = req.get("params")?;
    let name = params.get("name")?.as_str()?;
    let tag = action_tag(name)?;
    let mut args = match params.get("arguments") {
        None => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return None,
    };
    args.insert("action".into(), json!(tag));
    let action: AgentAction = serde_json::from_value(Value::Object(args)).ok()?;
    Some((id, name.to_string(), action))
}

/// Async entry point used by the stdio server: supports cancellation-aware screen waits and
/// non-blocking paced input execution.
pub(super) async fn handle_mcp_message_cancellable(
    msg: &str,
    backend: Arc<dyn AgentServerBackend>,
    tracker: &mut InputStateTracker,
    pos: &mut (f32, f32),
) -> Option<String> {
    if let Some((id, last_frame_id, timeout_ms)) = parse_wait_for_screen_change(msg) {
        let result =
            match wait_for_screen_change_async(backend.as_ref(), last_frame_id, timeout_ms).await {
                Ok(content) => json!({"content":content,"isError":false}),
                Err(err) => tool_error(&err),
            };
        return Some(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string());
    }
    if let Some((id, name, action)) = parse_async_input_call(msg) {
        if !backend.is_session_alive() {
            let result = tool_error(&AgentFailure::session_closed());
            return Some(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string());
        }
        return match execute_agent_actions_async(&backend, &[action], tracker, pos, true).await {
            Ok(count) => Some(
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "content": [{"type":"text","text":format!("Dispatched {name} successfully ({count} events sent)")}],
                        "isError": false
                    }
                })
                .to_string(),
            ),
            Err(ActionDispatchError::Invalid(err)) => Some(error(id, -32602, &err)),
            Err(ActionDispatchError::Backend(err)) => {
                Some(json!({"jsonrpc":"2.0","id":id,"result":tool_error(&err)}).to_string())
            }
        };
    }
    handle_mcp_message(msg, backend, tracker, pos)
}

pub fn handle_mcp_message(
    msg: &str,
    backend: Arc<dyn AgentServerBackend>,
    tracker: &mut InputStateTracker,
    pos: &mut (f32, f32),
) -> Option<String> {
    let req: Value = match serde_json::from_str(msg) {
        Ok(req) => req,
        Err(err) => return Some(invalid(Value::Null, -32700, err)),
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    if !req.is_object()
        || req["jsonrpc"] != "2.0"
        || !req["method"].is_string()
        || !(id.is_null() || id.is_string() || id.is_number())
    {
        return Some(invalid(Value::Null, -32600, "Invalid request"));
    }
    // Notifications are not tool invocations: no response and no input dispatch.
    req.get("id")?;
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return Some(invalid(id, -32602, "Expected object params"));
    }
    let result = match req["method"].as_str()? {
        "initialize" => {
            json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mahord-mcp","version":"0.1.0"}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":super::list_mcp_tools()}),
        "tools/call" => {
            let call: Call = match serde_json::from_value(params) {
                Ok(call) => call,
                Err(err) => return Some(invalid(id, -32602, err)),
            };
            if call.name != "remote_release_all" && !backend.is_session_alive() {
                let result = tool_error(&AgentFailure::session_closed());
                return Some(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string());
            }
            let content = match call.name.as_str() {
                "remote_get_screen_info" => Ok(json!([{
                    "type": "text",
                    "text": json!(backend.get_extended_screen_info()).to_string()
                }])),
                "remote_wait_for_screen_change" => {
                    let last_frame_id = call.arguments.get("last_frame_id").and_then(|v| v.as_u64());
                    let timeout_ms = call
                        .arguments
                        .get("timeout_ms")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(5000)
                        .min(30000);

                    let start = std::time::Instant::now();
                    loop {
                        if !backend.is_session_alive() {
                            break Err(AgentFailure::session_closed());
                        }
                        if let Some(changed) = poll_screen_change(backend.as_ref(), last_frame_id) {
                            break Ok(changed);
                        }
                        if start.elapsed() >= std::time::Duration::from_millis(timeout_ms) {
                            break Ok(screen_change_timeout(last_frame_id));
                        }
                        std::thread::sleep(SCREEN_POLL_INTERVAL);
                    }
                }
                "remote_take_screenshot" => {
                    let options = match parse_screenshot_options(&call.arguments) {
                        Ok(options) => options,
                        Err(err) => return Some(invalid(id, -32602, err)),
                    };
                    match backend.get_latest_frame_snapshot() {
                        Some(snapshot) => {
                            let cursor = options
                                .include_cursor
                                .then(|| backend.get_cursor_overlay())
                                .flatten();
                            let screen = backend.get_extended_screen_info();
                            encode_nv12_screenshot_with_options(
                                snapshot.width,
                                snapshot.height,
                                &snapshot.buffer,
                                options,
                                cursor.as_ref(),
                            )
                            .map(|encoded| {
                                let mut meta = json!({
                                    "width": encoded.width,
                                    "height": encoded.height,
                                    "source_width": encoded.source_width,
                                    "source_height": encoded.source_height,
                                    "logical_width": screen.screen.logical_width,
                                    "logical_height": screen.screen.logical_height,
                                    "scale": screen.screen.scale,
                                    "active_display": screen.active_display,
                                    "format": encoded.format,
                                    "bytes": encoded.bytes,
                                });
                                if let Some(crop) = encoded.crop_applied {
                                    meta["crop"] = json!(crop);
                                }
                                if let Some(cursor) = screen.cursor {
                                    meta["cursor"] = json!(cursor);
                                }
                                if let Some(host_os) = screen.host_os {
                                    meta["host_os"] = json!(host_os);
                                }
                                if let Some(frame) = snapshot.metadata {
                                    meta["frame_id"] = json!(frame.frame_id);
                                    meta["timestamp_ms"] = json!(frame.timestamp_ms);
                                    meta["age_ms"] = json!(frame.age_ms);
                                }
                                json!([
                                    {"type":"image","data":encoded.base64,"mimeType":encoded.mime_type},
                                    {"type":"text","text":meta.to_string()}
                                ])
                            })
                            .map_err(AgentFailure::from)
                        }
                        None => Err(AgentFailure::new(
                            AgentErrorReason::NoFrame,
                            "no active frame received yet",
                        )),
                    }
                }
                "remote_switch_display" => {
                    let display_index = match call
                        .arguments
                        .get("display_index")
                        .and_then(Value::as_u64)
                        .and_then(|v| u8::try_from(v).ok())
                    {
                        Some(idx) if idx <= 15 => idx,
                        _ => return Some(invalid(id, -32602, "display_index must be an integer in 0..=15")),
                    };
                    backend
                        .switch_display(display_index)
                        .map(|info| json!([{"type":"text","text":json!(info).to_string()}]))
                        .map_err(AgentFailure::from)
                }
                "remote_clipboard_read" => backend
                    .read_clipboard()
                    .map(|text| json!([{"type":"text","text":json!({"text": text}).to_string()}]))
                    .map_err(AgentFailure::from),
                "remote_clipboard_write" => {
                    let Some(text) = call.arguments.get("text").and_then(Value::as_str) else {
                        return Some(invalid(id, -32602, "missing required string argument `text`"));
                    };
                    let bytes = text.len();
                    backend
                        .write_clipboard(text)
                        .map(|()| json!([{"type":"text","text":json!({"ok": true, "bytes": bytes}).to_string()}]))
                        .map_err(AgentFailure::from)
                }
                "remote_release_all" => release(backend.as_ref(), tracker, *pos)
                    .map(|count| {
                        json!([{"type":"text","text":format!("Released all states ({count} events sent)")}])
                    })
                    .map_err(AgentFailure::from),
                name => {
                    let Some(tag) = action_tag(name) else {
                        let failure =
                            AgentFailure::new(AgentErrorReason::UnknownTool, "Unknown tool");
                        return Some(error(id, -32602, &failure));
                    };
                    let mut args = call.arguments;
                    args.insert("action".into(), json!(tag));
                    let action: AgentAction = match serde_json::from_value(Value::Object(args)) {
                        Ok(action) => action,
                        Err(err) => return Some(invalid(id, -32602, err)),
                    };
                    let screen = backend.get_extended_screen_info();
                    let host_is_macos = screen
                        .host_os
                        .as_deref()
                        .is_some_and(|os| os.eq_ignore_ascii_case("macos"));
                    let steps = match convert_agent_action_to_steps(
                        &action,
                        tracker,
                        pos,
                        screen.screen.width as f32,
                        screen.screen.height as f32,
                        host_is_macos,
                    ) {
                        Ok(steps) => steps,
                        Err(err) => return Some(error(id, -32602, &err.into())),
                    };
                    let mut sent_count = 0usize;
                    let mut sent = Ok(());
                    for step in steps {
                        let result = match step {
                            InputStep::Sleep(_) => Ok(0),
                            InputStep::UnicodeText(text) => backend.send_unicode_text(&text, *pos),
                            InputStep::ClipboardPaste(text) => backend
                                .write_clipboard(&text)
                                .map(|()| 1)
                                .map_err(PartialSendError::from),
                            InputStep::Event(event) => backend
                                .send_input_event(event)
                                .map(|()| 1)
                                .map_err(PartialSendError::from),
                        };
                        match result {
                            Ok(n) => sent_count += n,
                            Err(PartialSendError { applied, message }) => {
                                sent_count += applied;
                                let message = match release(backend.as_ref(), tracker, *pos) {
                                    Ok(_) => message,
                                    Err(cleanup) => format!("{message}; cleanup: {cleanup}"),
                                };
                                sent = Err(AgentFailure::from(message)
                                    .with_applied(sent_count, std::slice::from_ref(&action)));
                                break;
                            }
                        }
                    }
                    sent.map(|()| {
                        json!([{"type":"text","text":format!("Dispatched {name} successfully ({sent_count} events sent)")}])
                    })
                }
            };
            match content {
                Ok(content) => json!({"content":content,"isError":false}),
                Err(err) => tool_error(&err),
            }
        }
        _ => {
            let failure = AgentFailure::new(AgentErrorReason::UnknownMethod, "Method not found");
            return Some(error(id, -32601, &failure));
        }
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}).to_string())
}
