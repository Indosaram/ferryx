//! App MCP (`ferryx-mcp-server`) tool definitions and parameter validation for
//! `remoteDesktopAgentV1` (`ferryx_rd_*`).

use crate::protocol::McpToolDefinition;
use crate::tools::McpToolError;
use serde_json::{json, Map, Value};

pub const TOOL_RD_STATUS: &str = "ferryx_rd_status";
pub const TOOL_RD_SCREEN_INFO: &str = "ferryx_rd_screen_info";
pub const TOOL_RD_SCREENSHOT: &str = "ferryx_rd_screenshot";
pub const TOOL_RD_WAIT_CHANGE: &str = "ferryx_rd_wait_change";
pub const TOOL_RD_SWITCH_DISPLAY: &str = "ferryx_rd_switch_display";
pub const TOOL_RD_ACT: &str = "ferryx_rd_act";
pub const TOOL_RD_CLIPBOARD_READ: &str = "ferryx_rd_clipboard_read";
pub const TOOL_RD_CLIPBOARD_WRITE: &str = "ferryx_rd_clipboard_write";
pub const TOOL_RD_DRIVER_CLAIM: &str = "ferryx_rd_driver_claim";
pub const TOOL_RD_DRIVER_RELEASE: &str = "ferryx_rd_driver_release";
pub const TOOL_RD_REQUEST_HELP: &str = "ferryx_rd_request_help";
pub const TOOL_RD_HANDOFF_STATUS: &str = "ferryx_rd_handoff_status";

fn def(name: &str, description: &str, input_schema: Value) -> McpToolDefinition {
    McpToolDefinition {
        name: name.to_string(),
        description: description.to_string(),
        input_schema,
    }
}

fn with_host(mut props: Map<String, Value>, required: &[&str]) -> Value {
    props.insert(
        "host".to_string(),
        json!({
            "type": "string",
            "description": "Optional paired host id, display label, or machine id; omit for the local desktop."
        }),
    );
    json!({
        "type": "object",
        "properties": Value::Object(props),
        "required": required
    })
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub fn rd_tool_definitions() -> Vec<McpToolDefinition> {
    vec![
        def(
            TOOL_RD_STATUS,
            "Inspect remote desktop host policy (enabled, allowAgentControl, allowInput, allowClipboard), hostOs, active driver lease, and human handoff state.",
            with_host(Map::new(), &[]),
        ),
        def(
            TOOL_RD_SCREEN_INFO,
            "Read screen dimensions (physical & logical), DPI scale, multi-monitor list, active display, host OS, and cursor position.",
            with_host(Map::new(), &[]),
        ),
        def(
            TOOL_RD_SCREENSHOT,
            "Capture the active remote desktop screen as an image plus JSON metadata (frameId, ageMs, dimensions, activeDisplay, cursor, hostOs). Supports format, quality, maxEdge, crop, and includeCursor.",
            with_host(
                obj(json!({
                    "format": { "type": "string", "enum": ["png", "jpeg"], "default": "jpeg" },
                    "quality": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "maxEdge": { "type": "integer", "minimum": 0, "maximum": 3840, "default": 1280 },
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
                    "includeCursor": { "type": "boolean", "default": true }
                })),
                &[],
            ),
        ),
        def(
            TOOL_RD_WAIT_CHANGE,
            "Wait until a video frame newer than lastFrameId arrives (or timeoutMs elapses).",
            with_host(
                obj(json!({
                    "lastFrameId": { "type": "integer", "minimum": 0 },
                    "timeoutMs": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 5000 }
                })),
                &[],
            ),
        ),
        def(
            TOOL_RD_SWITCH_DISPLAY,
            "Switch the active captured display on a multi-monitor desktop host (requires active driver lease).",
            with_host(
                obj(json!({
                    "displayIndex": { "type": "integer", "minimum": 0, "maximum": 15 },
                    "leaseToken": { "type": "string" }
                })),
                &["displayIndex"],
            ),
        ),
        def(
            TOOL_RD_ACT,
            "Perform a remote desktop input action (click, mouse_move, mouse_down, mouse_up, drag, scroll, key_press, key_down, key_up, hotkey, type_text, release_all).",
            with_host(
                obj(json!({
                    "action": { "type": "object", "description": "Action object tagged by `action`, e.g. {\"action\":\"click\",\"x\":0.5,\"y\":0.5,\"normalized\":true}" },
                    "leaseToken": { "type": "string" }
                })),
                &["action"],
            ),
        ),
        def(
            TOOL_RD_CLIPBOARD_READ,
            "Read non-concealed text from the target host clipboard (when allowClipboard is enabled).",
            with_host(Map::new(), &[]),
        ),
        def(
            TOOL_RD_CLIPBOARD_WRITE,
            "Write UTF-8 text to the target host clipboard (when allowClipboard is enabled; requires active driver lease).",
            with_host(
                obj(json!({
                    "text": { "type": "string" },
                    "leaseToken": { "type": "string" }
                })),
                &["text"],
            ),
        ),
        def(
            TOOL_RD_DRIVER_CLAIM,
            "Claim the exclusive remote desktop driver lease before sending input.",
            with_host(
                obj(json!({
                    "ttlSecs": { "type": "integer", "minimum": 5, "maximum": 300, "default": 30 }
                })),
                &[],
            ),
        ),
        def(
            TOOL_RD_DRIVER_RELEASE,
            "Release all held inputs and drop the remote desktop driver lease.",
            with_host(
                obj(json!({
                    "leaseToken": { "type": "string" }
                })),
                &[],
            ),
        ),
        def(
            TOOL_RD_REQUEST_HELP,
            "Pause agent desktop control and request human handoff (for 2FA, CAPTCHA, OS password/TCC/UAC prompts, or destructive confirmations).",
            with_host(
                obj(json!({
                    "reason": { "type": "string" },
                    "leaseToken": { "type": "string" }
                })),
                &["reason"],
            ),
        ),
        def(
            TOOL_RD_HANDOFF_STATUS,
            "Check the current remote desktop human handoff status (idle, pending, completed, cancelled).",
            with_host(Map::new(), &[]),
        ),
    ]
}

pub fn is_rd_tool(name: &str) -> bool {
    matches!(
        name,
        TOOL_RD_STATUS
            | TOOL_RD_SCREEN_INFO
            | TOOL_RD_SCREENSHOT
            | TOOL_RD_WAIT_CHANGE
            | TOOL_RD_SWITCH_DISPLAY
            | TOOL_RD_ACT
            | TOOL_RD_CLIPBOARD_READ
            | TOOL_RD_CLIPBOARD_WRITE
            | TOOL_RD_DRIVER_CLAIM
            | TOOL_RD_DRIVER_RELEASE
            | TOOL_RD_REQUEST_HELP
            | TOOL_RD_HANDOFF_STATUS
    )
}

fn validate_optional_host(args: &Value) -> Result<(), McpToolError> {
    if let Some(raw) = args.get("host").filter(|v| !v.is_null()) {
        let Some(s) = raw.as_str() else {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "`host` must be a string",
            ));
        };
        if s.trim().is_empty() {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "`host` must not be empty",
            ));
        }
    }
    Ok(())
}

pub fn validate_rd_tool_call(name: &str, args: &Value) -> Option<Result<(), McpToolError>> {
    if !is_rd_tool(name) {
        return None;
    }
    Some((|| {
        validate_optional_host(args)?;
        match name {
            TOOL_RD_STATUS
            | TOOL_RD_SCREEN_INFO
            | TOOL_RD_CLIPBOARD_READ
            | TOOL_RD_DRIVER_CLAIM
            | TOOL_RD_DRIVER_RELEASE
            | TOOL_RD_HANDOFF_STATUS => Ok(()),
            TOOL_RD_SCREENSHOT => {
                if let Some(fmt) = args.get("format").filter(|v| !v.is_null()) {
                    if !matches!(fmt.as_str(), Some("png" | "jpeg")) {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "`format` must be \"png\" or \"jpeg\"",
                        ));
                    }
                }
                if let Some(edge) = args.get("maxEdge").filter(|v| !v.is_null()) {
                    let Some(v) = edge.as_u64() else {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "`maxEdge` must be an integer 0..=3840",
                        ));
                    };
                    if v > 3840 {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "`maxEdge` must be <= 3840",
                        ));
                    }
                }
                Ok(())
            }
            TOOL_RD_WAIT_CHANGE => {
                if let Some(t) = args.get("timeoutMs").filter(|v| !v.is_null()) {
                    let Some(v) = t.as_u64() else {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "`timeoutMs` must be an integer 0..=30000",
                        ));
                    };
                    if v > 30_000 {
                        return Err(McpToolError::invalid_params(
                            "INVALID_PARAMS",
                            "`timeoutMs` must be <= 30000",
                        ));
                    }
                }
                Ok(())
            }
            TOOL_RD_SWITCH_DISPLAY => {
                let Some(idx) = args.get("displayIndex").and_then(Value::as_u64) else {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "missing required integer `displayIndex` (0..=15)",
                    ));
                };
                if idx > 15 {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "`displayIndex` must be in 0..=15",
                    ));
                }
                Ok(())
            }
            TOOL_RD_ACT => {
                let Some(obj) = args.get("action").and_then(Value::as_object) else {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "missing required object argument `action`",
                    ));
                };
                if !obj.get("action").is_some_and(Value::is_string) {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "`action` object must include a string `action` tag",
                    ));
                }
                Ok(())
            }
            TOOL_RD_CLIPBOARD_WRITE => {
                if !args.get("text").is_some_and(Value::is_string) {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "missing required string argument `text`",
                    ));
                }
                Ok(())
            }
            TOOL_RD_REQUEST_HELP => {
                let reason = args
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if reason.is_empty() || reason.len() > 512 {
                    return Err(McpToolError::invalid_params(
                        "INVALID_PARAMS",
                        "`reason` must be a non-empty string of at most 512 bytes",
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{dispatch_tool_call, UnavailableMcpBackend};

    #[test]
    fn rd_definitions_all_have_host_parameter() {
        let defs = rd_tool_definitions();
        assert_eq!(defs.len(), 12);
        for d in &defs {
            assert!(is_rd_tool(&d.name));
            assert!(d.input_schema["properties"]["host"].is_object());
        }
    }

    #[tokio::test]
    async fn rd_tool_validation_rejects_bad_params_and_reaches_backend_on_valid() {
        let bad = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_RD_SWITCH_DISPLAY,
            json!({"displayIndex": 99}),
        )
        .await
        .unwrap_err();
        assert_eq!(bad.error_code, "INVALID_PARAMS");

        let ok = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_RD_STATUS,
            json!({"host": "air"}),
        )
        .await
        .unwrap_err();
        assert_eq!(ok.error_code, "BACKEND_UNAVAILABLE");
    }
}
