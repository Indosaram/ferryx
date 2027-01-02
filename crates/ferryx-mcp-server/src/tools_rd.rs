//! App MCP (`ferryx-mcp-server`) tool definitions and parameter validation for
//! `remoteDesktopAgentV1` (`ferryx_rd_*`).

use crate::protocol::McpToolDefinition;
use crate::tools::McpToolError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const RD_APP_NOT_ALLOWED_CODE: &str = "RD_APP_NOT_ALLOWED";

/// Focused application identity reported by a host or caller for RD `--app` allowlist checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdFocusedApp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
}

impl RdFocusedApp {
    pub fn from_name(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            ..Self::default()
        }
    }

    pub fn from_bundle_id(bundle_id: impl Into<String>) -> Self {
        Self {
            bundle_id: Some(bundle_id.into()),
            ..Self::default()
        }
    }

    pub fn identifiers(&self) -> impl Iterator<Item = &str> {
        [
            self.name.as_deref(),
            self.bundle_id.as_deref(),
            self.process_name.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    }

    pub fn has_identity(&self) -> bool {
        self.identifiers().next().is_some()
    }

    pub fn display_label(&self) -> String {
        match (
            self.name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            self.bundle_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(name), Some(bundle)) => format!("{name} ({bundle})"),
            (Some(name), None) => name.to_owned(),
            (None, Some(bundle)) => bundle.to_owned(),
            (None, None) => self
                .process_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned(),
        }
    }
}

/// Structured refusal returned when an RD input action targets a non-allowlisted application.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdAppAllowlistRefusal {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_app: Option<RdFocusedApp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_apps: Vec<String>,
}

impl RdAppAllowlistRefusal {
    pub fn to_mcp_tool_error(&self) -> McpToolError {
        McpToolError::invalid_params(self.code.as_str(), self.message.as_str()).with_details(
            json!({
                "code": self.code,
                "allowedApps": self.allowed_apps,
                "focusedApp": self.focused_app,
            }),
        )
    }
}

/// Case-insensitive, wildcard-free per-app allowlist for Remote Desktop tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppAllowlist {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    allowed_apps: Vec<String>,
}

impl AppAllowlist {
    /// Parses, validates, normalizes, and deduplicates app names / bundle IDs.
    pub fn parse<I, S>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = Vec::new();
        for raw in entries {
            let trimmed = raw.as_ref().trim();
            if trimmed.is_empty() {
                return Err("`allowedApps` entries must not be empty".to_owned());
            }
            if trimmed.len() > 256 {
                return Err("`allowedApps` entries must be at most 256 bytes".to_owned());
            }
            if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
                return Err("`allowedApps` entries must not contain control characters".to_owned());
            }
            if trimmed.contains('*') || trimmed.contains('?') {
                return Err(format!(
                    "`allowedApps` entry `{trimmed}` must not contain wildcards (`*` or `?`)"
                ));
            }
            let lower = trimmed.to_ascii_lowercase();
            if !normalized.iter().any(|existing| existing == &lower) {
                normalized.push(lower);
            }
        }
        Ok(Self {
            allowed_apps: normalized,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.allowed_apps.is_empty()
    }

    pub fn entries(&self) -> &[String] {
        &self.allowed_apps
    }

    pub fn matches_identifier(&self, candidate: &str) -> bool {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        self.allowed_apps
            .iter()
            .any(|allowed| allowed == &lower || strip_ext(allowed) == strip_ext(&lower))
    }

    pub fn matches_focused_app(&self, focused: &RdFocusedApp) -> bool {
        focused
            .identifiers()
            .any(|ident| self.matches_identifier(ident))
    }

    /// Checks `focused` against this allowlist, failing closed with [`RD_APP_NOT_ALLOWED_CODE`].
    pub fn check_focused_app(
        &self,
        focused: Option<&RdFocusedApp>,
    ) -> Result<(), RdAppAllowlistRefusal> {
        if self.is_empty() {
            return Ok(());
        }
        let Some(app) = focused.filter(|app| app.has_identity()) else {
            return Err(RdAppAllowlistRefusal {
                code: RD_APP_NOT_ALLOWED_CODE.to_owned(),
                message: format!(
                    "Remote desktop input refused: active focused application is unknown and cannot be verified against allowedApps [{}]",
                    self.allowed_apps.join(", ")
                ),
                focused_app: None,
                allowed_apps: self.allowed_apps.clone(),
            });
        };
        if self.matches_focused_app(app) {
            return Ok(());
        }
        Err(RdAppAllowlistRefusal {
            code: RD_APP_NOT_ALLOWED_CODE.to_owned(),
            message: format!(
                "Remote desktop input refused: focused application `{}` is not in allowedApps [{}]",
                app.display_label(),
                self.allowed_apps.join(", ")
            ),
            focused_app: Some(app.clone()),
            allowed_apps: self.allowed_apps.clone(),
        })
    }
}

fn strip_ext(token: &str) -> &str {
    for suffix in [".app", ".exe"] {
        if let Some(stem) = token.strip_suffix(suffix) {
            if !stem.is_empty() {
                return stem;
            }
        }
    }
    token
}

/// Validates and extracts the optional `allowedApps` string array from RD tool arguments.
pub fn parse_allowed_apps_arg(args: &Value) -> Result<AppAllowlist, McpToolError> {
    let Some(raw) = args.get("allowedApps").filter(|v| !v.is_null()) else {
        return Ok(AppAllowlist::default());
    };
    let Some(arr) = raw.as_array() else {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            "`allowedApps` must be an array of application names or bundle IDs",
        ));
    };
    let mut items = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(s) = entry.as_str() else {
            return Err(McpToolError::invalid_params(
                "INVALID_PARAMS",
                "each entry in `allowedApps` must be a string",
            ));
        };
        items.push(s);
    }
    AppAllowlist::parse(items).map_err(|msg| McpToolError::invalid_params("INVALID_PARAMS", msg))
}

/// Enforces the server-configured `server_allowlist` for an RD MCP tool call against the
/// OS-observed `os_focused_app` (never trusting any caller-supplied `focusedApp` or `allowedApps`
/// inside `args`).
///
/// Gates `TOOL_RD_ACT`, `TOOL_RD_CLIPBOARD_WRITE`, `TOOL_RD_CLIPBOARD_READ`, and
/// `TOOL_RD_SWITCH_DISPLAY`, failing closed when `os_focused_app` is `None` or outside
/// `server_allowlist`. Permits emergency `release_all` on `TOOL_RD_ACT` and observation /
/// driver-lease / handoff tools.
pub fn enforce_rd_tool_app_allowlist(
    server_allowlist: &AppAllowlist,
    tool_name: &str,
    args: &Value,
    os_focused_app: Option<&RdFocusedApp>,
) -> Result<(), McpToolError> {
    if server_allowlist.is_empty() {
        return Ok(());
    }
    match tool_name {
        TOOL_RD_ACT => {
            if args
                .get("action")
                .and_then(|a| a.get("action"))
                .and_then(Value::as_str)
                == Some("release_all")
            {
                return Ok(());
            }
            server_allowlist
                .check_focused_app(os_focused_app)
                .map_err(|refusal| refusal.to_mcp_tool_error())
        }
        TOOL_RD_CLIPBOARD_WRITE | TOOL_RD_CLIPBOARD_READ | TOOL_RD_SWITCH_DISPLAY => {
            server_allowlist
                .check_focused_app(os_focused_app)
                .map_err(|refusal| refusal.to_mcp_tool_error())
        }
        _ => Ok(()),
    }
}

/// Enforces `allowlist` on a `ferryx_rd_act` call against the OS-observed `focused_app`.
///
/// Permits emergency `release_all` actions so stuck keys/buttons can always be cleared.
pub fn enforce_rd_act_app_allowlist(
    allowlist: &AppAllowlist,
    action_args: &Value,
    focused_app: Option<&RdFocusedApp>,
) -> Result<(), McpToolError> {
    enforce_rd_tool_app_allowlist(allowlist, TOOL_RD_ACT, action_args, focused_app)
}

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
            "Inspect remote desktop host policy (enabled, allowAgentControl, allowInput, allowClipboard, allowedApps), hostOs, active driver lease, and human handoff state.",
            with_host(
                obj(json!({
                    "allowedApps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional per-app allowlist of application names or bundle IDs (case-insensitive, no wildcards)."
                    }
                })),
                &[],
            ),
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

fn reject_untrusted_focus_or_policy_override(
    name: &str,
    args: &Value,
) -> Result<(), McpToolError> {
    if args
        .get("focusedApp")
        .or_else(|| args.get("focused_app"))
        .is_some_and(|v| !v.is_null())
    {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            "`focusedApp` is host-observed and cannot be supplied by tool arguments",
        ));
    }
    if matches!(
        name,
        TOOL_RD_ACT | TOOL_RD_CLIPBOARD_WRITE | TOOL_RD_CLIPBOARD_READ | TOOL_RD_SWITCH_DISPLAY
    ) && args.get("allowedApps").is_some_and(|v| !v.is_null())
    {
        return Err(McpToolError::invalid_params(
            "INVALID_PARAMS",
            "`allowedApps` is a server-configured policy and cannot be overridden via tool arguments",
        ));
    }
    Ok(())
}

pub fn validate_rd_tool_call(name: &str, args: &Value) -> Option<Result<(), McpToolError>> {
    if !is_rd_tool(name) {
        return None;
    }
    Some((|| {
        validate_optional_host(args)?;
        reject_untrusted_focus_or_policy_override(name, args)?;
        match name {
            TOOL_RD_STATUS => {
                parse_allowed_apps_arg(args)?;
                Ok(())
            }
            TOOL_RD_SCREEN_INFO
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

    #[tokio::test]
    async fn rd_allowed_apps_validates_wildcards_and_enforces_focused_app() {
        // Wildcard and empty entries are rejected on both status and act.
        for bad in [json!(["*"]), json!(["com.apple.*"]), json!([""]), json!(["  "])] {
            let err = dispatch_tool_call(
                &UnavailableMcpBackend,
                TOOL_RD_STATUS,
                json!({ "allowedApps": bad }),
            )
            .await
            .unwrap_err();
            assert_eq!(err.error_code, "INVALID_PARAMS");
        }

        // Valid allowedApps on status reaches backend.
        let status_ok = dispatch_tool_call(
            &UnavailableMcpBackend,
            TOOL_RD_STATUS,
            json!({ "allowedApps": ["Safari", "com.apple.Terminal"] }),
        )
        .await
        .unwrap_err();
        assert_eq!(status_ok.error_code, "BACKEND_UNAVAILABLE");

        // Caller-supplied focusedApp or allowedApps override on gated tools is rejected as
        // INVALID_PARAMS so untrusted callers can never spoof focus or override server policy.
        for spoof in [
            json!({
                "action": { "action": "click", "x": 0.5, "y": 0.5, "normalized": true },
                "focusedApp": { "name": "Safari" }
            }),
            json!({
                "action": { "action": "click", "x": 0.5, "y": 0.5, "normalized": true },
                "allowedApps": ["Safari"]
            }),
        ] {
            let err = dispatch_tool_call(&UnavailableMcpBackend, TOOL_RD_ACT, spoof)
                .await
                .unwrap_err();
            assert_eq!(err.error_code, "INVALID_PARAMS");
        }

        // Server-side enforcement covers act, clipboard_write, clipboard_read, and switch_display
        // against OS-observed focus, ignoring any caller-injected focusedApp/allowedApps in args,
        // and NEVER skips enforcement when os_focused_app is None (fail closed).
        let server_allowlist = AppAllowlist::parse(["com.apple.Safari"]).unwrap();
        let safari = RdFocusedApp::from_bundle_id("COM.APPLE.SAFARI");
        let finder = RdFocusedApp::from_name("Finder");

        let gated_calls = [
            (
                TOOL_RD_ACT,
                json!({
                    "action": { "action": "click", "x": 0.5, "y": 0.5, "normalized": true },
                    "focusedApp": { "name": "Safari" },
                    "allowedApps": []
                }),
            ),
            (TOOL_RD_CLIPBOARD_WRITE, json!({ "text": "secret" })),
            (TOOL_RD_CLIPBOARD_READ, json!({})),
            (TOOL_RD_SWITCH_DISPLAY, json!({ "displayIndex": 1 })),
        ];
        for (tool, args) in &gated_calls {
            let none_err = enforce_rd_tool_app_allowlist(&server_allowlist, tool, args, None)
                .unwrap_err();
            assert_eq!(none_err.error_code, RD_APP_NOT_ALLOWED_CODE, "{tool}");

            let wrong_err =
                enforce_rd_tool_app_allowlist(&server_allowlist, tool, args, Some(&finder))
                    .unwrap_err();
            assert_eq!(wrong_err.error_code, RD_APP_NOT_ALLOWED_CODE, "{tool}");
            assert_eq!(
                wrong_err.details.as_ref().and_then(|d| d["code"].as_str()),
                Some(RD_APP_NOT_ALLOWED_CODE)
            );

            assert!(
                enforce_rd_tool_app_allowlist(&server_allowlist, tool, args, Some(&safari)).is_ok(),
                "{tool} must allow matching OS-observed focus"
            );
        }

        // Emergency release_all and read-only/lease/handoff tools remain allowed even when focus
        // is unknown or another app is focused.
        assert!(enforce_rd_tool_app_allowlist(
            &server_allowlist,
            TOOL_RD_ACT,
            &json!({ "action": { "action": "release_all" } }),
            None,
        )
        .is_ok());
        for exempt_tool in [
            TOOL_RD_STATUS,
            TOOL_RD_SCREEN_INFO,
            TOOL_RD_SCREENSHOT,
            TOOL_RD_WAIT_CHANGE,
            TOOL_RD_DRIVER_CLAIM,
            TOOL_RD_DRIVER_RELEASE,
            TOOL_RD_REQUEST_HELP,
            TOOL_RD_HANDOFF_STATUS,
        ] {
            assert!(
                enforce_rd_tool_app_allowlist(&server_allowlist, exempt_tool, &json!({}), None)
                    .is_ok(),
                "{exempt_tool} must remain allowed"
            );
        }
    }
}
