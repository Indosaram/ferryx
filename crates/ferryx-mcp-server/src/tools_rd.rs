//! App MCP (`ferryx-mcp-server`) tool definitions and parameter validation for
//! `remoteDesktopAgentV1` (`ferryx_rd_*`).

use crate::protocol::McpToolDefinition;
use crate::tools::McpToolError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const RD_APP_NOT_ALLOWED_CODE: &str = "RD_APP_NOT_ALLOWED";
pub const RD_ALLOWED_APPS_ENV: &str = "FERRYX_RD_ALLOWED_APPS";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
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

/// Parses an ambient `FERRYX_RD_ALLOWED_APPS` environment value (JSON string array or newline-
/// separated entries) into a validated [`AppAllowlist`].
pub fn parse_rd_allowed_apps_env(raw: Option<&str>) -> Result<AppAllowlist, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(AppAllowlist::default());
    };
    if raw.starts_with('[') {
        let entries: Vec<String> = serde_json::from_str(raw)
            .map_err(|err| format!("invalid {RD_ALLOWED_APPS_ENV} JSON array: {err}"))?;
        return AppAllowlist::parse(entries);
    }
    let entries: Vec<&str> = raw
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    AppAllowlist::parse(entries)
}

pub fn parse_macos_frontmost_output(raw: &str) -> Option<RdFocusedApp> {
    let line = raw.lines().next()?.trim_end_matches(['\r', '\n']);
    let (raw_name, raw_bundle) = match line.split_once('\t') {
        Some((n, b)) => (n.trim(), b.trim()),
        None => (line.trim(), ""),
    };
    let clean = |s: &str| {
        (!s.is_empty() && !s.eq_ignore_ascii_case("missing value")).then(|| s.to_owned())
    };
    let name = clean(raw_name);
    let bundle_id = clean(raw_bundle);
    let app = RdFocusedApp {
        process_name: name.clone(),
        name,
        bundle_id,
        window_title: None,
    };
    app.has_identity().then_some(app)
}

pub fn parse_hyprctl_activewindow_json(raw: &str) -> Option<RdFocusedApp> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let class = value
        .get("class")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let initial_class = value
        .get("initialClass")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let app = RdFocusedApp {
        name: class.clone().or_else(|| initial_class.clone()),
        bundle_id: initial_class.filter(|ic| class.as_deref() != Some(ic.as_str())),
        process_name: class,
        window_title: title,
    };
    app.has_identity().then_some(app)
}

pub fn parse_xprop_wm_class(raw: &str) -> Option<RdFocusedApp> {
    let (_, rhs) = raw.split_once('=')?;
    let mut quoted = Vec::new();
    let mut in_quotes = false;
    let mut cur = String::new();
    for ch in rhs.chars() {
        if ch == '"' {
            if in_quotes {
                let trimmed = cur.trim();
                if !trimmed.is_empty() {
                    quoted.push(trimmed.to_owned());
                }
                cur.clear();
            }
            in_quotes = !in_quotes;
        } else if in_quotes {
            cur.push(ch);
        }
    }
    let process_name = quoted.first().cloned();
    let name = quoted.get(1).cloned().or_else(|| process_name.clone());
    let app = RdFocusedApp {
        name,
        bundle_id: None,
        process_name,
        window_title: None,
    };
    app.has_identity().then_some(app)
}

pub fn parse_windows_foreground_output(raw: &str) -> Option<RdFocusedApp> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    let (raw_proc, raw_title) = match line.split_once('\t') {
        Some((p, t)) => (p.trim(), t.trim()),
        None => (line, ""),
    };
    if raw_proc.is_empty() {
        return None;
    }
    let app = RdFocusedApp {
        name: Some(raw_proc.to_owned()),
        bundle_id: None,
        process_name: Some(raw_proc.to_owned()),
        window_title: (!raw_title.is_empty()).then(|| raw_title.to_owned()),
    };
    app.has_identity().then_some(app)
}

#[cfg(any(target_os = "linux", test))]
fn resolve_linux_frontmost_app(
    is_hyprland: bool,
    query_hyprland: impl FnOnce() -> Option<RdFocusedApp>,
    query_x11: impl FnOnce() -> Option<RdFocusedApp>,
) -> Option<RdFocusedApp> {
    if is_hyprland {
        // On Hyprland, NEVER fall through to X11 `xdotool`: XWayland can report a stale X11
        // window while a native Wayland window is actually focused.
        return query_hyprland();
    }
    query_x11()
}

/// Queries the local OS for the currently focused (frontmost) application.
///
/// Returns `None` on any query error, missing helper, or unsupported display server so callers
/// enforcing an [`AppAllowlist`] fail closed (`RD_APP_NOT_ALLOWED`).
pub fn detect_local_frontmost_app() -> Option<RdFocusedApp> {
    #[cfg(target_os = "macos")]
    {
        let script = r#"tell application "System Events"
set p to first application process whose frontmost is true
set n to name of p
set b to ""
try
set b to bundle identifier of p
end try
return n & tab & b
end tell"#;
        let output = std::process::Command::new("osascript")
            .args(["-e", script])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        parse_macos_frontmost_output(&text)
    }

    #[cfg(target_os = "linux")]
    {
        let is_hyprland = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some();
        resolve_linux_frontmost_app(
            is_hyprland,
            || {
                let output = std::process::Command::new("hyprctl")
                    .args(["activewindow", "-j"])
                    .stdin(std::process::Stdio::null())
                    .output()
                    .ok()?;
                if !output.status.success() {
                    return None;
                }
                let text = String::from_utf8(output.stdout).ok()?;
                parse_hyprctl_activewindow_json(&text)
            },
            || {
                let win_out = std::process::Command::new("xdotool")
                    .arg("getactivewindow")
                    .stdin(std::process::Stdio::null())
                    .output()
                    .ok()?;
                if !win_out.status.success() {
                    return None;
                }
                let win_id_owned = String::from_utf8(win_out.stdout).ok()?;
                let win_id = win_id_owned.trim();
                if win_id.is_empty() || !win_id.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let mut app = std::process::Command::new("xprop")
                    .args(["-id", win_id, "WM_CLASS"])
                    .stdin(std::process::Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .and_then(|s| parse_xprop_wm_class(&s));
                if app.is_none() {
                    if let Ok(cls_out) = std::process::Command::new("xdotool")
                        .args(["getwindowclassname", win_id])
                        .stdin(std::process::Stdio::null())
                        .output()
                    {
                        if cls_out.status.success() {
                            if let Ok(cls) = String::from_utf8(cls_out.stdout) {
                                let trimmed = cls.trim();
                                if !trimmed.is_empty() {
                                    app = Some(RdFocusedApp {
                                        name: Some(trimmed.to_owned()),
                                        bundle_id: None,
                                        process_name: Some(trimmed.to_owned()),
                                        window_title: None,
                                    });
                                }
                            }
                        }
                    }
                }
                if let Some(ref mut found) = app {
                    if let Ok(pid_out) = std::process::Command::new("xdotool")
                        .args(["getwindowpid", win_id])
                        .stdin(std::process::Stdio::null())
                        .output()
                    {
                        if pid_out.status.success() {
                            if let Ok(pid_str) = String::from_utf8(pid_out.stdout) {
                                let pid_str = pid_str.trim();
                                if !pid_str.is_empty()
                                    && pid_str.bytes().all(|b| b.is_ascii_digit())
                                {
                                    if let Ok(comm) =
                                        std::fs::read_to_string(format!("/proc/{pid_str}/comm"))
                                    {
                                        let comm = comm.trim();
                                        if !comm.is_empty() {
                                            found.process_name = Some(comm.to_owned());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                app.filter(RdFocusedApp::has_identity)
            },
        )
    }

    #[cfg(target_os = "windows")]
    {
        let ps = r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class FxWin { [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint pid); }'; $h = [FxWin]::GetForegroundWindow(); if ($h -eq [IntPtr]::Zero) { exit 1 }; $p = 0; [void][FxWin]::GetWindowThreadProcessId($h, [ref]$p); if ($p -eq 0) { exit 1 }; $proc = Get-Process -Id $p -ErrorAction Stop; Write-Output ($proc.ProcessName + "`t" + $proc.MainWindowTitle)"#;
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", ps])
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        parse_windows_foreground_output(&text)
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Returns `true` when `tool_name` with `args` is gated by a non-empty per-app allowlist.
pub fn rd_tool_requires_app_allowlist(tool_name: &str, args: &Value) -> bool {
    match tool_name {
        TOOL_RD_ACT => {
            args.get("action")
                .and_then(|a| a.get("action"))
                .and_then(Value::as_str)
                != Some("release_all")
        }
        TOOL_RD_CLIPBOARD_WRITE | TOOL_RD_CLIPBOARD_READ | TOOL_RD_SWITCH_DISPLAY => true,
        _ => false,
    }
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
    if server_allowlist.is_empty() || !rd_tool_requires_app_allowlist(tool_name, args) {
        return Ok(());
    }
    server_allowlist
        .check_focused_app(os_focused_app)
        .map_err(|refusal| refusal.to_mcp_tool_error())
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

    #[test]
    fn shared_frontmost_parsers_and_hyprland_fail_closed_without_x11_fallthrough() {
        let mac = parse_macos_frontmost_output("Safari\tcom.apple.Safari\n").unwrap();
        assert_eq!(mac.name.as_deref(), Some("Safari"));
        assert_eq!(mac.bundle_id.as_deref(), Some("com.apple.Safari"));
        assert!(parse_macos_frontmost_output("missing value\tmissing value\n").is_none());

        let hypr = parse_hyprctl_activewindow_json(
            r#"{"class":"firefox","initialClass":"org.mozilla.firefox","title":"Docs"}"#,
        )
        .unwrap();
        assert_eq!(hypr.name.as_deref(), Some("firefox"));
        assert_eq!(hypr.bundle_id.as_deref(), Some("org.mozilla.firefox"));
        assert_eq!(hypr.window_title.as_deref(), Some("Docs"));
        assert!(parse_hyprctl_activewindow_json("{}").is_none());

        let xprop = parse_xprop_wm_class(r#"WM_CLASS(STRING) = "code", "Code""#).unwrap();
        assert_eq!(xprop.process_name.as_deref(), Some("code"));
        assert_eq!(xprop.name.as_deref(), Some("Code"));

        let win = parse_windows_foreground_output("notepad\tUntitled\r\n").unwrap();
        assert_eq!(win.process_name.as_deref(), Some("notepad"));
        assert_eq!(win.window_title.as_deref(), Some("Untitled"));

        // Hyprland session: empty/failed hyprctl MUST return None and NEVER fall through to X11.
        let hypr_none = resolve_linux_frontmost_app(
            true,
            || None,
            || panic!("Hyprland must never fall through to X11 xdotool"),
        );
        assert!(hypr_none.is_none());

        let hypr_some = resolve_linux_frontmost_app(
            true,
            || Some(hypr.clone()),
            || panic!("Hyprland must never call X11 fallback"),
        );
        assert_eq!(hypr_some, Some(hypr));

        // Non-Hyprland Linux session uses X11 query.
        let x11_some = resolve_linux_frontmost_app(
            false,
            || panic!("non-Hyprland must not call hyprctl"),
            || Some(xprop.clone()),
        );
        assert_eq!(x11_some, Some(xprop));

        // Env parser accepts JSON arrays & newline lists, rejects wildcards.
        assert_eq!(
            parse_rd_allowed_apps_env(Some(r#"["Safari","com.apple.Terminal"]"#))
                .unwrap()
                .entries(),
            &["safari".to_owned(), "com.apple.terminal".to_owned()]
        );
        assert!(parse_rd_allowed_apps_env(Some(r#"["*"]"#)).is_err());
    }
}
