//! `ferryx-cli [<host>] rd ...`: FFmpeg-free Remote Desktop agent CLI (`remoteDesktopAgentV1`).
//!
//! Every command prints one structured JSON value on stdout:
//! - Success: `{"ok": true, ...}` (exit 0)
//! - Failure: `{"ok": false, "code": "<CODE>", "message": "..."}` (exit 2/3/4/5)

use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use ferryx_daemon_protocol::protocol::{
    AppAllowlist, RdAgentCropRect, RdAgentInputAction, RdAgentMouseButton, RdAgentOp,
    RdAgentScreenshotFormat, RdAppAllowlistRefusal, RdFocusedApp, RdShareOp, RdShareScope,
    RD_ALLOWED_APPS_ENV, RD_APP_NOT_ALLOWED_CODE,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::browser_mcp::mcp_registration::{self, parse_rd_admin, run_rd_admin};
use crate::ipc::browser_cli::{
    browser_cli_socket_path, send_browser_cli_request_at_path_as, BrowserCliRequest,
    BrowserCliResponse,
};
use crate::ipc::IpcError;
use crate::paired_host::inventory::HostView;

pub const RD_SUBCOMMAND: &str = "rd";

pub const EXIT_OK: i32 = 0;
pub const EXIT_INVALID: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;
pub const EXIT_OTHER: i32 = 5;

const USAGE: &str = "usage: ferryx-cli [<host>] rd <status|info|screenshot|wait-change|display switch <index>|click|move|mouse-down|mouse-up|drag|scroll|key|key-down|key-up|hotkey|type|release-all|clipboard <read|write>|driver <claim|heartbeat|release>|handoff <request|status|done>|share <issue|list|revoke|join|open>|disconnect|mcp [--host <id>] [--app <app>]...>";

const SHARE_USAGE: &str = "usage: ferryx-cli [<host>] rd share <issue --scope <watch|control> --ttl <secs> [--label <text>]|list|revoke <share-id>|join <link-or-ticket> [--open]|open <share-id>>";

/// Starts the part of a share link that carries the ticket. A link may have any address before
/// it; `rd share join` reads only what follows.
const JOIN_FRAGMENT: &str = "#join=";

#[derive(Debug, Clone, PartialEq)]
pub enum RdCliCommand {
    Op {
        host: Option<String>,
        op: RdAgentOp,
        screenshot_out: Option<PathBuf>,
        screenshot_base64: bool,
    },
    Share {
        host: Option<String>,
        op: RdShareOp,
        /// Open the viewer on the share once it is joined.
        open: bool,
    },
    /// Opens the viewer of the running app on a share this device joined.
    ShareOpen {
        host: String,
        grant_id: String,
    },
    McpServe {
        host: Option<String>,
        allowed_apps: Vec<String>,
    },
    McpAdmin(mcp_registration::McpAdminCommand),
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

#[cfg(any(target_os = "macos", test))]
fn parse_macos_frontmost_output(raw: &str) -> Option<RdFocusedApp> {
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

#[cfg(any(target_os = "linux", test))]
fn parse_hyprctl_activewindow_json(raw: &str) -> Option<RdFocusedApp> {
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

#[cfg(any(target_os = "linux", test))]
fn parse_xprop_wm_class(raw: &str) -> Option<RdFocusedApp> {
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

#[cfg(any(target_os = "windows", test))]
fn parse_windows_foreground_output(raw: &str) -> Option<RdFocusedApp> {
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

/// Queries the local OS for the currently focused (frontmost) application.
///
/// Returns `None` on any query error, missing helper, or unsupported display server so callers
/// enforcing an [`AppAllowlist`] fail closed (`RD_APP_NOT_ALLOWED`).
pub(crate) fn detect_local_frontmost_app() -> Option<RdFocusedApp> {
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
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
            if let Ok(output) = std::process::Command::new("hyprctl")
                .args(["activewindow", "-j"])
                .stdin(std::process::Stdio::null())
                .output()
            {
                if output.status.success() {
                    if let Ok(text) = String::from_utf8(output.stdout) {
                        if let Some(app) = parse_hyprctl_activewindow_json(&text) {
                            return Some(app);
                        }
                    }
                }
            }
        }
        if let Ok(win_out) = std::process::Command::new("xdotool")
            .arg("getactivewindow")
            .stdin(std::process::Stdio::null())
            .output()
        {
            if win_out.status.success() {
                if let Ok(win_id) = String::from_utf8(win_out.stdout) {
                    let win_id = win_id.trim();
                    if !win_id.is_empty() && win_id.bytes().all(|b| b.is_ascii_digit()) {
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
                        if app.as_ref().is_some_and(RdFocusedApp::has_identity) {
                            return app;
                        }
                    }
                }
            }
        }
        None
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

/// Enforces `allowed_apps` on `op` using real OS focus detection (`detect_local`) for local
/// desktop targets and failing closed (`RD_APP_NOT_ALLOWED`) for remote targets where local OS
/// focus cannot verify the remote host's frontmost application.
pub(crate) fn enforce_rd_op_allowlist(
    allowed_apps: &AppAllowlist,
    target_host: Option<&str>,
    op: &RdAgentOp,
    detect_local: impl FnOnce() -> Option<RdFocusedApp>,
) -> Result<(), RdAppAllowlistRefusal> {
    if allowed_apps.is_empty() || !AppAllowlist::op_requires_allowlist(op) {
        return Ok(());
    }
    if let Some(remote_host) = target_host {
        return Err(RdAppAllowlistRefusal {
            code: RD_APP_NOT_ALLOWED_CODE.to_owned(),
            message: format!(
                "Remote desktop operation `{}` refused: cannot verify focused application on remote host `{remote_host}` against local --app allowlist [{}]",
                op.name(),
                allowed_apps.entries().join(", ")
            ),
            focused_app: None,
            allowed_apps: allowed_apps.entries().to_vec(),
        });
    }
    let focused = detect_local();
    allowed_apps.check_op(op, focused.as_ref())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredRdLease {
    controller_id: String,
    lease_token: String,
}

fn sanitize_host_key(host: Option<&str>) -> String {
    match host {
        None => "local".to_owned(),
        Some(h) if h.is_empty() => "remote".to_owned(),
        Some(h) => {
            // Percent-encode every byte outside `[A-Za-z0-9-]` so distinct hosts
            // like `host.1` and `host_1` never collide on disk.
            let mut out = String::with_capacity(h.len());
            for byte in h.bytes() {
                if byte.is_ascii_alphanumeric() || byte == b'-' {
                    out.push(byte as char);
                } else {
                    use std::fmt::Write as _;
                    let _ = write!(out, "%{byte:02x}");
                }
            }
            if out.is_empty() {
                "remote".to_owned()
            } else {
                out
            }
        }
    }
}

fn lease_file_path(host: Option<&str>) -> Option<PathBuf> {
    let base = ferryx_foundation::worktree_naming::data_dir_with_env(|k| std::env::var_os(k))?;
    Some(
        base.join("rd-leases")
            .join(format!("{}.json", sanitize_host_key(host))),
    )
}

fn load_stored_lease(host: Option<&str>) -> Option<StoredRdLease> {
    let path = lease_file_path(host)?;
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn save_stored_lease(host: Option<&str>, lease: &StoredRdLease) {
    let Some(path) = lease_file_path(host) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(lease) {
        let _ = std::fs::write(&path, bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

fn clear_stored_lease(host: Option<&str>) {
    if let Some(path) = lease_file_path(host) {
        let _ = std::fs::remove_file(path);
    }
}

fn default_screenshot_path(
    format: RdAgentScreenshotFormat,
    frame_id: Option<u64>,
) -> Result<PathBuf, String> {
    let base = ferryx_foundation::worktree_naming::data_dir_with_env(|k| std::env::var_os(k))
        .ok_or_else(|| "cannot resolve Ferryx data directory for screenshot output".to_string())?;
    let dir = base.join("agent-screenshots").join("rd");
    std::fs::create_dir_all(&dir).map_err(|e| format!("failed to create screenshot dir: {e}"))?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let ext = match format {
        RdAgentScreenshotFormat::Png => "png",
        RdAgentScreenshotFormat::Jpeg => "jpg",
    };
    let fid = frame_id.unwrap_or(0);
    Ok(dir.join(format!("rd-{now_ms}-f{fid}.{ext}")))
}

fn write_screenshot_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create screenshot parent dir: {e}"))?;
        }
    }
    std::fs::write(path, bytes).map_err(|e| format!("failed to write screenshot file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn parse_button(value: &str) -> Result<RdAgentMouseButton, String> {
    match value.to_ascii_lowercase().as_str() {
        "left" => Ok(RdAgentMouseButton::Left),
        "right" => Ok(RdAgentMouseButton::Right),
        "middle" => Ok(RdAgentMouseButton::Middle),
        other => Err(format!(
            "invalid button `{other}`; expected left, right, or middle"
        )),
    }
}

fn parse_f32_flag(name: &str, value: &str) -> Result<f32, String> {
    let parsed: f32 = value
        .parse()
        .map_err(|_| format!("{name} must be a number, got `{value}`"))?;
    if !parsed.is_finite() {
        return Err(format!("{name} must be a finite number"));
    }
    Ok(parsed)
}

fn parse_crop(raw: &str, normalized: bool) -> Result<RdAgentCropRect, String> {
    let parts: Vec<f32> = raw
        .split(',')
        .map(|p| parse_f32_flag("--crop", p.trim()))
        .collect::<Result<Vec<_>, _>>()?;
    if parts.len() != 4 {
        return Err("--crop expects x,y,width,height".into());
    }
    if parts[2] <= 0.0 || parts[3] <= 0.0 {
        return Err("--crop width and height must be positive".into());
    }
    Ok(RdAgentCropRect {
        x: parts[0],
        y: parts[1],
        width: parts[2],
        height: parts[3],
        normalized,
    })
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

/// The one-time ticket a viewer joins with. Redeeming needs the share id and its secret, so the
/// ticket carries both: `<share id>.<secret>`.
fn join_ticket(grant_id: &str, secret: &str) -> String {
    format!("{grant_id}.{secret}")
}

/// The share id and secret in a `#join=` link or in the bare ticket.
fn parse_join_ticket(input: &str) -> Result<(String, String), String> {
    let ticket = input
        .split_once(JOIN_FRAGMENT)
        .map_or(input, |(_, ticket)| ticket);
    match ticket.split_once('.') {
        Some((grant_id, secret)) if is_share_word(grant_id) && is_share_word(secret) => {
            Ok((grant_id.to_owned(), secret.to_owned()))
        }
        _ => Err(format!(
            "not a share link or ticket; expected `{JOIN_FRAGMENT}<ticket>` or the ticket itself (quote the link, a shell drops an unquoted #)"
        )),
    }
}

/// Share ids and secrets are alphanumeric.
fn is_share_word(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn parse_share(tail: &[String], host: Option<String>) -> Result<RdCliCommand, String> {
    let mut words = Vec::new();
    let (mut scope, mut ttl_secs, mut label) = (None, None, None);
    let mut open = false;
    let verb = tail.first().map(String::as_str);
    let issuing = verb == Some("issue");
    let mut i = 0;
    while i < tail.len() {
        match tail[i].as_str() {
            "--scope" if issuing => {
                scope = Some(match next_val(tail, &mut i, "--scope")? {
                    "watch" => RdShareScope::Watch,
                    "control" => RdShareScope::Control,
                    _ => return Err("--scope must be watch or control".into()),
                });
            }
            "--ttl" if issuing => {
                let value = next_val(tail, &mut i, "--ttl")?;
                let ttl = value.parse::<u32>().ok().filter(|ttl| *ttl > 0);
                ttl_secs = Some(ttl.ok_or("--ttl must be a whole number of seconds above 0")?);
            }
            "--label" if issuing => label = Some(next_val(tail, &mut i, "--label")?.to_owned()),
            "--open" if verb == Some("join") => open = true,
            flag if flag.starts_with("--") => {
                return Err(format!("unknown argument for `rd share`: `{flag}`"))
            }
            word => words.push(word),
        }
        i += 1;
    }
    let op = match words.as_slice() {
        ["issue"] => RdShareOp::Issue {
            label: label.unwrap_or_default(),
            scope: scope.ok_or("`rd share issue` requires --scope <watch|control>")?,
            ttl_secs: ttl_secs.ok_or("`rd share issue` requires --ttl <secs>")?,
        },
        ["list"] => RdShareOp::List,
        ["revoke", grant_id] => RdShareOp::Revoke {
            grant_id: (*grant_id).to_owned(),
        },
        [verb @ ("join" | "open"), _] if host.is_none() => {
            return Err(format!(
                "`rd share {verb}` needs the machine that issued the share: pass --host <id>"
            ));
        }
        ["join", link] => {
            let (grant_id, ticket) = parse_join_ticket(link)?;
            RdShareOp::Redeem { grant_id, ticket }
        }
        ["open", grant_id] if is_share_word(grant_id) => {
            return Ok(RdCliCommand::ShareOpen {
                host: host.ok_or(SHARE_USAGE)?,
                grant_id: (*grant_id).to_owned(),
            });
        }
        _ => return Err(SHARE_USAGE.into()),
    };
    Ok(RdCliCommand::Share { host, op, open })
}

/// What the CLI prints for a share operation the host answered.
fn share_output(op: &RdShareOp, mut value: Value) -> Result<Value, (&'static str, String)> {
    match op {
        RdShareOp::Issue { .. } => {
            let (Some(grant_id), Some(secret)) =
                (value["grantId"].as_str(), value["ticket"].as_str())
            else {
                return Err((
                    "INTERNAL_ERROR",
                    "the share answer carries no ticket".into(),
                ));
            };
            let ticket = join_ticket(grant_id, secret);
            value["link"] = json!(format!("{JOIN_FRAGMENT}{ticket}"));
            value["ticket"] = json!(ticket);
        }
        RdShareOp::Revoke { grant_id } if value["revoked"] != json!(true) => {
            return Err((
                "RD_NOT_FOUND",
                format!("share `{grant_id}` has ended or does not exist"),
            ));
        }
        _ => {}
    }
    value["ok"] = json!(true);
    Ok(value)
}

/// A refused share command: its code, message and details.
type ShareFailure = (String, String, Option<Value>);

/// The paired host `name` names, by the id the viewer knows it under.
async fn share_host(
    client: &crate::daemon::DaemonClient,
    name: &str,
) -> Result<HostView, ShareFailure> {
    let hosts = client.paired_host_list().await.map_err(|error| {
        (
            error.code,
            error.message,
            error.details.map(|details| *details),
        )
    })?;
    super::host_ref::resolve_host(&hosts, name)
        .map_err(|miss| (miss.code.to_owned(), miss.message.clone(), miss.details()))
}

/// Asks the running app to open its viewer on the share. The app must be this machine's desktop
/// one, so the request never falls back to the daemon. What the share allows, and whether it
/// still runs, is the host's answer to the viewer.
async fn open_share(host: HostView, grant_id: &str) -> Result<(), ShareFailure> {
    let response = send_browser_cli_request_at_path_as(
        BrowserCliRequest::OpenRemoteDesktopShare {
            host_id: host.host_id,
            label: host.display_label,
            grant_id: grant_id.to_owned(),
        },
        &browser_cli_socket_path(),
        None,
    )
    .await
    .map_err(|error| {
        let error = IpcError::from(error);
        (error.code.to_string(), error.message, error.details)
    })?;
    match response {
        BrowserCliResponse::RemoteDesktopShareOpening => Ok(()),
        BrowserCliResponse::Error {
            code,
            message,
            details,
        } => Err((code, message, details)),
        other => Err((
            "INTERNAL_ERROR".into(),
            format!("unexpected response: {other:?}"),
            None,
        )),
    }
}

/// A share that is joined but not on screen: its ticket is spent, so the answer keeps the share
/// and the command that opens it.
fn joined_not_opened(joined: Value, grant_id: &str, failure: ShareFailure) -> ShareFailure {
    let (code, message, _) = failure;
    (
        code,
        format!("joined, but the viewer did not open ({message}); run `rd share open {grant_id}`"),
        Some(json!({ "share": joined })),
    )
}

async fn share_command(
    client: crate::daemon::DaemonClient,
    host: Option<String>,
    op: RdShareOp,
    open: bool,
) -> Result<Value, ShareFailure> {
    // Before the ticket is spent: an unknown machine cannot be opened.
    let viewer_host = match (&host, open) {
        (Some(name), true) => Some(share_host(&client, name).await?),
        _ => None,
    };
    let answer = client
        .remote_desktop_share(host, op.clone())
        .await
        .map_err(|error| (error.code.to_string(), error.message, error.details))?;
    let mut value =
        share_output(&op, answer).map_err(|(code, message)| (code.to_owned(), message, None))?;
    if let (Some(host), RdShareOp::Redeem { grant_id, .. }) = (viewer_host, &op) {
        if let Err(failure) = open_share(host, grant_id).await {
            return Err(joined_not_opened(value, grant_id, failure));
        }
        value["opening"] = json!(true);
    }
    Ok(value)
}

async fn share_open_command(
    client: crate::daemon::DaemonClient,
    host: String,
    grant_id: String,
) -> Result<Value, ShareFailure> {
    let host = share_host(&client, &host).await?;
    open_share(host, &grant_id).await?;
    Ok(json!({ "ok": true, "grantId": grant_id, "opening": true }))
}

fn run_share<Work>(work: impl FnOnce(crate::daemon::DaemonClient) -> Work) -> i32
where
    Work: std::future::Future<Output = Result<Value, ShareFailure>>,
{
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            print_err(
                "INTERNAL_ERROR",
                &format!("runtime init failed: {err}"),
                None,
            );
            return EXIT_OTHER;
        }
    };
    let client =
        crate::daemon::DaemonClient::existing_only(crate::daemon::daemon_restart_wait_from_env());
    match rt.block_on(work(client)) {
        Ok(value) => {
            println!("{value}");
            EXIT_OK
        }
        Err((code, message, details)) => {
            print_err(&code, &message, details);
            exit_code_for_error(&code)
        }
    }
}

pub fn parse_rd_cli(raw_args: &[String]) -> Result<RdCliCommand, String> {
    if raw_args.get(1).map(String::as_str) != Some(RD_SUBCOMMAND) {
        return Err(USAGE.to_string());
    }
    let args = raw_args;
    let mut resolved_host: Option<String> = None;

    // Consume leading `--host <id>` / `--json` flags that appear before the subcommand verb.
    let mut verb_idx = 2;
    while verb_idx < args.len() {
        match args[verb_idx].as_str() {
            "--host" => {
                let value = args
                    .get(verb_idx + 1)
                    .ok_or_else(|| "--host requires a value".to_string())?
                    .to_owned();
                resolved_host = Some(value);
                verb_idx += 2;
            }
            "--json" => {
                verb_idx += 1;
            }
            _ => break,
        }
    }
    let verb = args
        .get(verb_idx)
        .map(String::as_str)
        .ok_or_else(|| USAGE.to_string())?;
    let raw_tail = &args[verb_idx + 1..];

    if verb == "mcp" {
        if let Some(parsed) = parse_rd_admin(raw_tail) {
            if resolved_host.is_some() {
                return Err(
                    "`rd mcp status|register|unregister` runs locally and does not accept --host"
                        .into(),
                );
            }
            return parsed.map(RdCliCommand::McpAdmin);
        }
        // `rd mcp [--host <id>] [--app <NAME_OR_BUNDLE_ID>]...`
        let mut mcp_host = resolved_host;
        let mut raw_apps: Vec<String> = Vec::new();
        let mut i = 0;
        while i < raw_tail.len() {
            let tok = raw_tail[i].as_str();
            if tok == "--host" {
                mcp_host = Some(next_val(raw_tail, &mut i, "--host")?.to_owned());
            } else if let Some(val) = tok.strip_prefix("--host=") {
                if val.trim().is_empty() {
                    return Err("--host requires a value".into());
                }
                mcp_host = Some(val.trim().to_owned());
            } else if tok == "--app" {
                raw_apps.push(next_val(raw_tail, &mut i, "--app")?.to_owned());
            } else if let Some(val) = tok.strip_prefix("--app=") {
                raw_apps.push(val.to_owned());
            } else if tok == "--json" {
                // accepted no-op
            } else {
                return Err(format!("unknown argument for `rd mcp`: `{tok}`"));
            }
            i += 1;
        }
        let allowlist = AppAllowlist::parse(&raw_apps)?;
        return Ok(RdCliCommand::McpServe {
            host: mcp_host,
            allowed_apps: allowlist.into_entries(),
        });
    }

    // For freeform text/key verbs, keep raw tokens intact so literal `--json` / `--host` inside
    // user text is never silently stripped or reinterpreted as a target host.
    let preserves_freeform = matches!(
        verb,
        "type" | "clipboard" | "key" | "key-down" | "key-up" | "hotkey"
    );
    let mut tail: Vec<String> = Vec::new();
    if preserves_freeform {
        tail.extend(raw_tail.iter().cloned());
    } else {
        let mut idx = 0;
        while idx < raw_tail.len() {
            match raw_tail[idx].as_str() {
                "--host" => {
                    resolved_host = Some(next_val(raw_tail, &mut idx, "--host")?.to_owned());
                }
                "--json" => {}
                other => tail.push(other.to_owned()),
            }
            idx += 1;
        }
    }

    let op_cmd = |op: RdAgentOp| {
        Ok(RdCliCommand::Op {
            host: resolved_host.clone(),
            op,
            screenshot_out: None,
            screenshot_base64: false,
        })
    };

    match verb {
        "status" => {
            if !tail.is_empty() {
                return Err(format!(
                    "unexpected arguments for `rd status`: {}",
                    tail.join(" ")
                ));
            }
            op_cmd(RdAgentOp::Status)
        }
        "info" => {
            if !tail.is_empty() {
                return Err(format!(
                    "unexpected arguments for `rd info`: {}",
                    tail.join(" ")
                ));
            }
            op_cmd(RdAgentOp::ScreenInfo)
        }
        "disconnect" => {
            if !tail.is_empty() {
                return Err(format!(
                    "unexpected arguments for `rd disconnect`: {}",
                    tail.join(" ")
                ));
            }
            op_cmd(RdAgentOp::Disconnect)
        }
        "release-all" => {
            let mut lease_token = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => {
                        return Err(format!("unknown argument for `rd release-all`: `{other}`"))
                    }
                }
                i += 1;
            }
            op_cmd(RdAgentOp::ReleaseAll { lease_token })
        }
        "screenshot" => {
            let mut format = RdAgentScreenshotFormat::Jpeg;
            let mut quality = None;
            let mut max_edge = None;
            let mut crop_raw: Option<String> = None;
            let mut normalized = false;
            let mut include_cursor = true;
            let mut out: Option<PathBuf> = None;
            let mut base64_flag = false;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--format" => {
                        format = match next_val(&tail, &mut i, "--format")?
                            .to_ascii_lowercase()
                            .as_str()
                        {
                            "png" => RdAgentScreenshotFormat::Png,
                            "jpeg" | "jpg" => RdAgentScreenshotFormat::Jpeg,
                            other => {
                                return Err(format!(
                                    "invalid --format `{other}`; expected png or jpeg"
                                ))
                            }
                        };
                    }
                    "--quality" => {
                        let q: u8 = next_val(&tail, &mut i, "--quality")?
                            .parse()
                            .map_err(|_| "--quality must be an integer 1..=100".to_string())?;
                        if !(1..=100).contains(&q) {
                            return Err("--quality must be in 1..=100".into());
                        }
                        quality = Some(q);
                    }
                    "--max-edge" => {
                        let edge: u32 = next_val(&tail, &mut i, "--max-edge")?
                            .parse()
                            .map_err(|_| "--max-edge must be a non-negative integer".to_string())?;
                        if edge > 3840 {
                            return Err("--max-edge must be <= 3840".into());
                        }
                        max_edge = Some(edge);
                    }
                    "--crop" => crop_raw = Some(next_val(&tail, &mut i, "--crop")?.to_owned()),
                    "--normalized" => normalized = true,
                    "--cursor" => include_cursor = true,
                    "--no-cursor" => include_cursor = false,
                    "--out" => out = Some(PathBuf::from(next_val(&tail, &mut i, "--out")?)),
                    "--base64" => base64_flag = true,
                    other => {
                        return Err(format!("unknown argument for `rd screenshot`: `{other}`"))
                    }
                }
                i += 1;
            }
            let crop = match crop_raw {
                Some(raw) => Some(parse_crop(&raw, normalized)?),
                None => None,
            };
            Ok(RdCliCommand::Op {
                host: resolved_host,
                op: RdAgentOp::Screenshot {
                    format,
                    quality,
                    max_edge,
                    crop,
                    include_cursor,
                },
                screenshot_out: out,
                screenshot_base64: base64_flag,
            })
        }
        "wait-change" => {
            let mut last_frame_id = None;
            let mut timeout_ms = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--last-frame-id" => {
                        last_frame_id = Some(
                            next_val(&tail, &mut i, "--last-frame-id")?
                                .parse::<u64>()
                                .map_err(|_| "--last-frame-id must be an integer".to_string())?,
                        );
                    }
                    "--timeout-ms" => {
                        timeout_ms = Some(
                            next_val(&tail, &mut i, "--timeout-ms")?
                                .parse::<u64>()
                                .map_err(|_| "--timeout-ms must be an integer".to_string())?,
                        );
                    }
                    other => {
                        return Err(format!("unknown argument for `rd wait-change`: `{other}`"))
                    }
                }
                i += 1;
            }
            op_cmd(RdAgentOp::WaitScreenChange {
                last_frame_id,
                timeout_ms,
            })
        }
        "display" => {
            if tail.first().map(String::as_str) != Some("switch") {
                return Err(
                    "usage: ferryx-cli [<host>] rd display switch <index> [--lease <token>]".into(),
                );
            }
            let raw_idx = tail
                .get(1)
                .ok_or_else(|| "display switch requires <index>".to_string())?;
            let display_index: u8 = raw_idx
                .parse()
                .map_err(|_| format!("invalid display index `{raw_idx}`"))?;
            let mut lease_token = None;
            let mut i = 2;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => {
                        return Err(format!(
                            "unknown argument for `rd display switch`: `{other}`"
                        ))
                    }
                }
                i += 1;
            }
            op_cmd(RdAgentOp::SwitchDisplay {
                display_index,
                lease_token,
            })
        }
        "click" => {
            let mut x = None;
            let mut y = None;
            let mut button = RdAgentMouseButton::Left;
            let mut count = 1u32;
            let mut normalized = false;
            let mut lease_token = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--x" => x = Some(parse_f32_flag("--x", next_val(&tail, &mut i, "--x")?)?),
                    "--y" => y = Some(parse_f32_flag("--y", next_val(&tail, &mut i, "--y")?)?),
                    "--button" => button = parse_button(next_val(&tail, &mut i, "--button")?)?,
                    "--count" => {
                        count = next_val(&tail, &mut i, "--count")?
                            .parse()
                            .map_err(|_| "--count must be a positive integer".to_string())?;
                        if count == 0 {
                            return Err("--count must be >= 1".into());
                        }
                    }
                    "--normalized" => normalized = true,
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => return Err(format!("unknown argument for `rd click`: `{other}`")),
                }
                i += 1;
            }
            let (Some(x), Some(y)) = (x, y) else {
                return Err("`rd click` requires --x and --y".into());
            };
            op_cmd(RdAgentOp::Action {
                action: RdAgentInputAction::Click {
                    x,
                    y,
                    button,
                    count,
                    normalized,
                },
                lease_token,
            })
        }
        "move" => {
            let mut x = None;
            let mut y = None;
            let mut normalized = false;
            let mut lease_token = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--x" => x = Some(parse_f32_flag("--x", next_val(&tail, &mut i, "--x")?)?),
                    "--y" => y = Some(parse_f32_flag("--y", next_val(&tail, &mut i, "--y")?)?),
                    "--normalized" => normalized = true,
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => return Err(format!("unknown argument for `rd move`: `{other}`")),
                }
                i += 1;
            }
            let (Some(x), Some(y)) = (x, y) else {
                return Err("`rd move` requires --x and --y".into());
            };
            op_cmd(RdAgentOp::Action {
                action: RdAgentInputAction::MouseMove { x, y, normalized },
                lease_token,
            })
        }
        "mouse-down" | "mouse-up" => {
            let mut button = RdAgentMouseButton::Left;
            let mut lease_token = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--button" => button = parse_button(next_val(&tail, &mut i, "--button")?)?,
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => return Err(format!("unknown argument for `rd {verb}`: `{other}`")),
                }
                i += 1;
            }
            let action = if verb == "mouse-down" {
                RdAgentInputAction::MouseDown { button }
            } else {
                RdAgentInputAction::MouseUp { button }
            };
            op_cmd(RdAgentOp::Action {
                action,
                lease_token,
            })
        }
        "drag" => {
            let mut start_x = None;
            let mut start_y = None;
            let mut end_x = None;
            let mut end_y = None;
            let mut button = RdAgentMouseButton::Left;
            let mut steps = 10u32;
            let mut duration_ms = 200u64;
            let mut normalized = false;
            let mut lease_token = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--start-x" => {
                        start_x = Some(parse_f32_flag(
                            "--start-x",
                            next_val(&tail, &mut i, "--start-x")?,
                        )?)
                    }
                    "--start-y" => {
                        start_y = Some(parse_f32_flag(
                            "--start-y",
                            next_val(&tail, &mut i, "--start-y")?,
                        )?)
                    }
                    "--end-x" => {
                        end_x = Some(parse_f32_flag(
                            "--end-x",
                            next_val(&tail, &mut i, "--end-x")?,
                        )?)
                    }
                    "--end-y" => {
                        end_y = Some(parse_f32_flag(
                            "--end-y",
                            next_val(&tail, &mut i, "--end-y")?,
                        )?)
                    }
                    "--button" => button = parse_button(next_val(&tail, &mut i, "--button")?)?,
                    "--steps" => {
                        steps = next_val(&tail, &mut i, "--steps")?
                            .parse()
                            .map_err(|_| "--steps must be an integer".to_string())?;
                    }
                    "--duration-ms" => {
                        duration_ms = next_val(&tail, &mut i, "--duration-ms")?
                            .parse()
                            .map_err(|_| "--duration-ms must be an integer".to_string())?;
                    }
                    "--normalized" => normalized = true,
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => return Err(format!("unknown argument for `rd drag`: `{other}`")),
                }
                i += 1;
            }
            let (Some(start_x), Some(start_y), Some(end_x), Some(end_y)) =
                (start_x, start_y, end_x, end_y)
            else {
                return Err("`rd drag` requires --start-x, --start-y, --end-x, and --end-y".into());
            };
            op_cmd(RdAgentOp::Action {
                action: RdAgentInputAction::Drag {
                    start_x,
                    start_y,
                    end_x,
                    end_y,
                    button,
                    steps,
                    duration_ms,
                    normalized,
                },
                lease_token,
            })
        }
        "scroll" => {
            let mut dx = 0.0f32;
            let mut dy = 0.0f32;
            let mut saw_delta = false;
            let mut x = None;
            let mut y = None;
            let mut normalized = false;
            let mut lease_token = None;
            let mut i = 0;
            while i < tail.len() {
                match tail[i].as_str() {
                    "--dx" => {
                        dx = parse_f32_flag("--dx", next_val(&tail, &mut i, "--dx")?)?;
                        saw_delta = true;
                    }
                    "--dy" => {
                        dy = parse_f32_flag("--dy", next_val(&tail, &mut i, "--dy")?)?;
                        saw_delta = true;
                    }
                    "--x" => x = Some(parse_f32_flag("--x", next_val(&tail, &mut i, "--x")?)?),
                    "--y" => y = Some(parse_f32_flag("--y", next_val(&tail, &mut i, "--y")?)?),
                    "--normalized" => normalized = true,
                    "--lease" => lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned()),
                    other => return Err(format!("unknown argument for `rd scroll`: `{other}`")),
                }
                i += 1;
            }
            if !saw_delta {
                return Err("`rd scroll` requires --dx and/or --dy".into());
            }
            op_cmd(RdAgentOp::Action {
                action: RdAgentInputAction::Scroll {
                    dx,
                    dy,
                    x,
                    y,
                    normalized,
                },
                lease_token,
            })
        }
        "key" => {
            let mut key: Option<String> = None;
            let mut hold_ms = 50u64;
            let mut lease_token = None;
            let mut literal = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if !literal {
                    match tok {
                        "--" => {
                            literal = true;
                            i += 1;
                            continue;
                        }
                        "--host" if key.is_none() => {
                            resolved_host = Some(next_val(&tail, &mut i, "--host")?.to_owned());
                            i += 1;
                            continue;
                        }
                        "--json" => {
                            i += 1;
                            continue;
                        }
                        "--hold-ms" => {
                            hold_ms = next_val(&tail, &mut i, "--hold-ms")?
                                .parse()
                                .map_err(|_| "--hold-ms must be an integer".to_string())?;
                            i += 1;
                            continue;
                        }
                        "--lease" => {
                            lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned());
                            i += 1;
                            continue;
                        }
                        flag if flag.len() > 1 && flag.starts_with('-') => {
                            return Err(format!("unknown flag for `rd key`: `{flag}`"));
                        }
                        _ => {}
                    }
                }
                if key.is_some() {
                    return Err("`rd key` accepts one key name".into());
                }
                key = Some(tok.to_owned());
                i += 1;
            }
            let key = key.ok_or_else(|| "`rd key` requires a key name".to_string())?;
            Ok(RdCliCommand::Op {
                host: resolved_host,
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::KeyPress { key, hold_ms },
                    lease_token,
                },
                screenshot_out: None,
                screenshot_base64: false,
            })
        }
        "key-down" | "key-up" => {
            let mut key: Option<String> = None;
            let mut lease_token = None;
            let mut literal = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if !literal {
                    match tok {
                        "--" => {
                            literal = true;
                            i += 1;
                            continue;
                        }
                        "--host" if key.is_none() => {
                            resolved_host = Some(next_val(&tail, &mut i, "--host")?.to_owned());
                            i += 1;
                            continue;
                        }
                        "--json" => {
                            i += 1;
                            continue;
                        }
                        "--lease" => {
                            lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned());
                            i += 1;
                            continue;
                        }
                        flag if flag.len() > 1 && flag.starts_with('-') => {
                            return Err(format!("unknown flag for `rd {verb}`: `{flag}`"));
                        }
                        _ => {}
                    }
                }
                if key.is_some() {
                    return Err(format!("`rd {verb}` accepts one key name"));
                }
                key = Some(tok.to_owned());
                i += 1;
            }
            let key = key.ok_or_else(|| format!("`rd {verb}` requires a key name"))?;
            let action = if verb == "key-down" {
                RdAgentInputAction::KeyDown { key }
            } else {
                RdAgentInputAction::KeyUp { key }
            };
            Ok(RdCliCommand::Op {
                host: resolved_host,
                op: RdAgentOp::Action {
                    action,
                    lease_token,
                },
                screenshot_out: None,
                screenshot_base64: false,
            })
        }
        "hotkey" => {
            let mut keys: Vec<String> = Vec::new();
            let mut lease_token = None;
            let mut literal = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if !literal {
                    match tok {
                        "--" => {
                            literal = true;
                            i += 1;
                            continue;
                        }
                        "--host" if keys.is_empty() => {
                            resolved_host = Some(next_val(&tail, &mut i, "--host")?.to_owned());
                            i += 1;
                            continue;
                        }
                        "--json" => {
                            i += 1;
                            continue;
                        }
                        "--lease" => {
                            lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned());
                            i += 1;
                            continue;
                        }
                        flag if flag.len() > 1 && flag.starts_with('-') => {
                            return Err(format!("unknown flag for `rd hotkey`: `{flag}`"));
                        }
                        _ => {}
                    }
                }
                if tok == "+" {
                    keys.push("+".to_owned());
                } else {
                    for part in tok.split('+').filter(|p| !p.trim().is_empty()) {
                        keys.push(part.trim().to_owned());
                    }
                }
                i += 1;
            }
            if keys.is_empty() {
                return Err("`rd hotkey` requires at least one key".into());
            }
            Ok(RdCliCommand::Op {
                host: resolved_host,
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::Hotkey { keys },
                    lease_token,
                },
                screenshot_out: None,
                screenshot_base64: false,
            })
        }
        "type" => {
            let mut words: Vec<String> = Vec::new();
            let mut delay_ms = 20u64;
            let mut paste_mode = false;
            let mut lease_token = None;
            let mut literal = false;
            let mut i = 0;
            while i < tail.len() {
                let tok = tail[i].as_str();
                if !literal {
                    match tok {
                        "--" => {
                            literal = true;
                            i += 1;
                            continue;
                        }
                        "--host" if words.is_empty() => {
                            resolved_host = Some(next_val(&tail, &mut i, "--host")?.to_owned());
                            i += 1;
                            continue;
                        }
                        "--json" if words.is_empty() => {
                            i += 1;
                            continue;
                        }
                        "--delay-ms" => {
                            delay_ms = next_val(&tail, &mut i, "--delay-ms")?
                                .parse()
                                .map_err(|_| "--delay-ms must be an integer".to_string())?;
                            i += 1;
                            continue;
                        }
                        "--paste" => {
                            paste_mode = true;
                            i += 1;
                            continue;
                        }
                        "--lease" => {
                            lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned());
                            i += 1;
                            continue;
                        }
                        _ => {}
                    }
                }
                words.push(tok.to_owned());
                i += 1;
            }
            let text = words.join(" ");
            if text.is_empty() {
                return Err("`rd type` requires non-empty text".into());
            }
            Ok(RdCliCommand::Op {
                host: resolved_host,
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::TypeText {
                        text,
                        delay_ms,
                        paste_mode,
                    },
                    lease_token,
                },
                screenshot_out: None,
                screenshot_base64: false,
            })
        }
        "clipboard" => match tail.first().map(String::as_str) {
            Some("read") => {
                let mut i = 1;
                while i < tail.len() {
                    match tail[i].as_str() {
                        "--host" => {
                            resolved_host = Some(next_val(&tail, &mut i, "--host")?.to_owned());
                        }
                        "--json" => {}
                        _ => return Err("`rd clipboard read` takes no extra arguments".into()),
                    }
                    i += 1;
                }
                Ok(RdCliCommand::Op {
                    host: resolved_host,
                    op: RdAgentOp::ClipboardRead,
                    screenshot_out: None,
                    screenshot_base64: false,
                })
            }
            Some("write") => {
                let mut words: Vec<String> = Vec::new();
                let mut from_stdin = false;
                let mut lease_token = None;
                let mut literal = false;
                let mut i = 1;
                while i < tail.len() {
                    let tok = tail[i].as_str();
                    if !literal {
                        match tok {
                            "--" => {
                                literal = true;
                                i += 1;
                                continue;
                            }
                            "--host" if words.is_empty() => {
                                resolved_host = Some(next_val(&tail, &mut i, "--host")?.to_owned());
                                i += 1;
                                continue;
                            }
                            "--json" if words.is_empty() => {
                                i += 1;
                                continue;
                            }
                            "--stdin" => {
                                from_stdin = true;
                                i += 1;
                                continue;
                            }
                            "--lease" => {
                                lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned());
                                i += 1;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    words.push(tok.to_owned());
                    i += 1;
                }
                let text = if from_stdin {
                    let mut buf = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buf)
                        .map_err(|e| format!("failed reading stdin: {e}"))?;
                    buf
                } else {
                    words.join(" ")
                };
                if text.is_empty() {
                    return Err("`rd clipboard write` requires text or --stdin".into());
                }
                Ok(RdCliCommand::Op {
                    host: resolved_host,
                    op: RdAgentOp::ClipboardWrite { text, lease_token },
                    screenshot_out: None,
                    screenshot_base64: false,
                })
            }
            _ => Err("usage: ferryx-cli [<host>] rd clipboard <read|write <text>|--stdin>".into()),
        },
        "driver" => match tail.first().map(String::as_str) {
            Some("claim") => {
                let mut ttl_secs = None;
                let mut i = 1;
                while i < tail.len() {
                    match tail[i].as_str() {
                        "--ttl-secs" => {
                            ttl_secs = Some(
                                next_val(&tail, &mut i, "--ttl-secs")?
                                    .parse::<u64>()
                                    .map_err(|_| "--ttl-secs must be an integer".to_string())?,
                            );
                        }
                        other => {
                            return Err(format!(
                                "unknown argument for `rd driver claim`: `{other}`"
                            ))
                        }
                    }
                    i += 1;
                }
                op_cmd(RdAgentOp::DriverClaim { ttl_secs })
            }
            Some("heartbeat") => {
                let mut lease_token = String::new();
                let mut i = 1;
                while i < tail.len() {
                    match tail[i].as_str() {
                        "--lease" => lease_token = next_val(&tail, &mut i, "--lease")?.to_owned(),
                        other => {
                            return Err(format!(
                                "unknown argument for `rd driver heartbeat`: `{other}`"
                            ))
                        }
                    }
                    i += 1;
                }
                op_cmd(RdAgentOp::DriverHeartbeat { lease_token })
            }
            Some("release") => {
                let mut lease_token = String::new();
                let mut i = 1;
                while i < tail.len() {
                    match tail[i].as_str() {
                        "--lease" => lease_token = next_val(&tail, &mut i, "--lease")?.to_owned(),
                        other => {
                            return Err(format!(
                                "unknown argument for `rd driver release`: `{other}`"
                            ))
                        }
                    }
                    i += 1;
                }
                op_cmd(RdAgentOp::DriverRelease { lease_token })
            }
            _ => Err("usage: ferryx-cli [<host>] rd driver <claim|heartbeat|release>".into()),
        },
        "handoff" => match tail.first().map(String::as_str) {
            Some("request") => {
                let mut reason = None;
                let mut lease_token = None;
                let mut i = 1;
                while i < tail.len() {
                    match tail[i].as_str() {
                        "--reason" => {
                            reason = Some(next_val(&tail, &mut i, "--reason")?.to_owned())
                        }
                        "--lease" => {
                            lease_token = Some(next_val(&tail, &mut i, "--lease")?.to_owned())
                        }
                        other => {
                            return Err(format!(
                                "unknown argument for `rd handoff request`: `{other}`"
                            ))
                        }
                    }
                    i += 1;
                }
                let reason = reason
                    .ok_or_else(|| "`rd handoff request` requires --reason <text>".to_string())?;
                op_cmd(RdAgentOp::RequestHelp {
                    reason,
                    lease_token,
                })
            }
            Some("status") => {
                if tail.len() > 1 {
                    return Err("`rd handoff status` takes no extra arguments".into());
                }
                op_cmd(RdAgentOp::HandoffStatus)
            }
            Some("done") => {
                let mut outcome = None;
                let mut i = 1;
                while i < tail.len() {
                    match tail[i].as_str() {
                        "--outcome" => {
                            let val = next_val(&tail, &mut i, "--outcome")?.to_ascii_lowercase();
                            if !matches!(val.as_str(), "completed" | "cancelled") {
                                return Err("--outcome must be completed or cancelled".into());
                            }
                            outcome = Some(val);
                        }
                        other => {
                            return Err(format!(
                                "unknown argument for `rd handoff done`: `{other}`"
                            ))
                        }
                    }
                    i += 1;
                }
                op_cmd(RdAgentOp::DoneHandoff { outcome })
            }
            _ => Err(
                "usage: ferryx-cli [<host>] rd handoff <request --reason <text>|status|done>"
                    .into(),
            ),
        },
        "share" => parse_share(&tail, resolved_host),
        other => Err(format!("unknown `rd` subcommand `{other}`\n{USAGE}")),
    }
}

fn exit_code_for_error(code: &str) -> i32 {
    match code {
        "INVALID_REQUEST" | "INVALID_PARAMS" | "PAYLOAD_TOO_LARGE" | "RD_SCREENSHOT_TOO_LARGE" => {
            EXIT_INVALID
        }
        "NOT_FOUND"
        | "RD_NOT_FOUND"
        | "DAEMON_UNAVAILABLE"
        | "HOST_UNAVAILABLE"
        | "PAIRED_HOST_UNAVAILABLE"
        // The desktop app that shows a share is not running.
        | "BROWSER_CLI_UNAVAILABLE" => EXIT_NOT_FOUND,
        "RD_UNSUPPORTED"
        | "RD_HOST_DISABLED"
        | "RD_AGENT_DISABLED"
        | "RD_INPUT_DISABLED"
        | "RD_CLIPBOARD_DISABLED"
        | "RD_PERMISSION_DENIED"
        | "RD_DRIVER_REQUIRED"
        | "RD_DRIVER_BUSY"
        | "RD_DRIVER_EXPIRED"
        | "RD_HANDOFF_ACTIVE"
        | "RD_SHARE_LIMIT"
        | "RD_SHARE_REFUSED"
        | "RD_SHARE_RELAY_REQUIRED"
        | "RD_SHARE_UNSUPPORTED"
        | "PERMISSION_DENIED"
        | RD_APP_NOT_ALLOWED_CODE
        | "AMBIGUOUS_HOST"
        | "MACHINE_ACCESS_REQUIRED"
        | "UNAUTHORIZED"
        | "FORBIDDEN" => EXIT_REFUSED,
        _ => EXIT_OTHER,
    }
}

fn print_err(code: &str, message: &str, details: Option<Value>) {
    let mut payload = json!({
        "ok": false,
        "code": code,
        "message": message,
    });
    if let Some(details) = details {
        payload["details"] = details;
    }
    println!("{payload}");
}

fn attach_stored_lease(op: &mut RdAgentOp, stored: Option<&StoredRdLease>) {
    let Some(stored) = stored else {
        return;
    };
    let token = stored.lease_token.clone();
    match op {
        RdAgentOp::DriverHeartbeat { lease_token } | RdAgentOp::DriverRelease { lease_token } => {
            if lease_token.is_empty() {
                *lease_token = token;
            }
        }
        RdAgentOp::SwitchDisplay { lease_token, .. }
        | RdAgentOp::Action { lease_token, .. }
        | RdAgentOp::Batch { lease_token, .. }
        | RdAgentOp::ReleaseAll { lease_token }
        | RdAgentOp::ClipboardWrite { lease_token, .. }
        | RdAgentOp::RequestHelp { lease_token, .. } => {
            if lease_token.is_none() {
                *lease_token = Some(token);
            }
        }
        _ => {}
    }
}

pub fn run_rd_cli(args: &[String]) -> i32 {
    let parsed = match parse_rd_cli(args) {
        Ok(cmd) => cmd,
        Err(message) => {
            print_err("INVALID_REQUEST", &message, None);
            return EXIT_INVALID;
        }
    };

    match parsed {
        RdCliCommand::McpAdmin(admin_cmd) => {
            let runner = crate::vault::mcp_register::SystemCliRunner::default();
            let mut stdout = std::io::stdout();
            match run_rd_admin(admin_cmd, None, &runner, &mut stdout) {
                Ok(()) => EXIT_OK,
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        RdCliCommand::McpServe { host, allowed_apps } => {
            if !allowed_apps.is_empty() {
                if let Ok(encoded) = serde_json::to_string(&allowed_apps) {
                    std::env::set_var(RD_ALLOWED_APPS_ENV, encoded);
                }
            }
            crate::rd_mcp::run_rd_mcp_stdio(host)
        }
        RdCliCommand::Share { host, op, open } => {
            run_share(|client| share_command(client, host, op, open))
        }
        RdCliCommand::ShareOpen { host, grant_id } => {
            run_share(|client| share_open_command(client, host, grant_id))
        }
        RdCliCommand::Op {
            host,
            mut op,
            screenshot_out,
            screenshot_base64,
        } => {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    print_err(
                        "INTERNAL_ERROR",
                        &format!("runtime init failed: {err}"),
                        None,
                    );
                    return EXIT_OTHER;
                }
            };

            let client = crate::daemon::DaemonClient::existing_only(
                crate::daemon::daemon_restart_wait_from_env(),
            );
            // Canonicalize paired host reference (label/machineId -> hostId) so the local lease
            // cache stays consistent regardless of how the host was addressed.
            let lease_key: Option<String> = match host.as_deref() {
                None => None,
                Some(raw) => {
                    let canonical = rt
                        .block_on(client.paired_host_list())
                        .ok()
                        .and_then(|hosts| {
                            hosts.into_iter().find_map(|h| {
                                (h.host_id.eq_ignore_ascii_case(raw)
                                    || h.machine_id.eq_ignore_ascii_case(raw)
                                    || h.display_label.eq_ignore_ascii_case(raw))
                                .then_some(h.host_id)
                            })
                        });
                    Some(canonical.unwrap_or_else(|| raw.to_owned()))
                }
            };
            let stored = load_stored_lease(lease_key.as_deref())
                .or_else(|| load_stored_lease(host.as_deref()));
            let controller_id = stored
                .as_ref()
                .map(|s| s.controller_id.clone())
                .unwrap_or_else(|| format!("cli-{}", uuid::Uuid::new_v4()));
            let controller_label = "ferryx-cli".to_owned();
            attach_stored_lease(&mut op, stored.as_ref());

            if matches!(
                &op,
                RdAgentOp::DriverHeartbeat { lease_token } | RdAgentOp::DriverRelease { lease_token }
                    if lease_token.is_empty()
            ) {
                print_err(
                    "RD_DRIVER_REQUIRED",
                    "no stored driver lease for this host; run `rd driver claim` first or pass --lease <token>",
                    None,
                );
                return EXIT_REFUSED;
            }

            // A local human operator running `ferryx-cli rd handoff done` outside an agent pane
            // uses the owner host-resolve request so the agent-side self-resolution guard never
            // blocks the owner even when the local lease file is present.
            let in_agent_pane =
                std::env::var_os("FERRYX_SESSION_ID").is_some_and(|id| !id.is_empty());
            if host.is_none() && !in_agent_pane {
                if let RdAgentOp::DoneHandoff { outcome } = op {
                    match rt.block_on(client.send_request(
                        crate::daemon::protocol::DaemonRequest::RemoteDesktopHostResolveHandoff {
                            request_id: None,
                            outcome,
                        },
                    )) {
                        Ok(crate::daemon::protocol::DaemonResponse::RemoteDesktopHostState {
                            state,
                        }) => {
                            println!("{}", json!({ "ok": true, "handoff": state.agent_handoff }));
                            return EXIT_OK;
                        }
                        Ok(crate::daemon::protocol::DaemonResponse::Error {
                            message,
                            code,
                            details,
                        }) => {
                            let code = code.unwrap_or_else(|| "INTERNAL_ERROR".to_owned());
                            print_err(&code, &message, details);
                            return exit_code_for_error(&code);
                        }
                        Ok(_) => {
                            print_err(
                                "INTERNAL_ERROR",
                                "unexpected daemon response while resolving handoff",
                                None,
                            );
                            return EXIT_OTHER;
                        }
                        Err(error) => {
                            let code = error.code.to_string();
                            print_err(&code, &error.message, error.details);
                            return exit_code_for_error(&code);
                        }
                    }
                }
            }

            let allowed_apps = match parse_rd_allowed_apps_env(
                std::env::var(RD_ALLOWED_APPS_ENV).ok().as_deref(),
            ) {
                Ok(list) => list,
                Err(err) => {
                    print_err(
                        "INVALID_REQUEST",
                        &format!("invalid {RD_ALLOWED_APPS_ENV}: {err}"),
                        None,
                    );
                    return EXIT_INVALID;
                }
            };
            if let Err(refusal) = enforce_rd_op_allowlist(
                &allowed_apps,
                host.as_deref(),
                &op,
                detect_local_frontmost_app,
            ) {
                print_err(
                    &refusal.code,
                    &refusal.message,
                    Some(json!({
                        "allowedApps": refusal.allowed_apps,
                        "focusedApp": refusal.focused_app,
                    })),
                );
                return EXIT_REFUSED;
            }

            let is_status = matches!(op, RdAgentOp::Status);
            let is_claim = matches!(op, RdAgentOp::DriverClaim { .. });
            let is_release_or_disconnect =
                matches!(op, RdAgentOp::DriverRelease { .. } | RdAgentOp::Disconnect);
            let screenshot_format = match &op {
                RdAgentOp::Screenshot { format, .. } => Some(*format),
                _ => None,
            };

            let result = rt.block_on(client.remote_desktop_agent(
                host.clone(),
                controller_id.clone(),
                controller_label,
                op,
            ));

            match result {
                Ok(mut value) => {
                    if is_status && !allowed_apps.is_empty() {
                        if let Some(obj) = value.as_object_mut() {
                            obj.insert("allowedApps".to_owned(), json!(allowed_apps.entries()));
                        }
                    }
                    if is_claim {
                        if let Some(token) = value.get("leaseToken").and_then(Value::as_str) {
                            save_stored_lease(
                                lease_key.as_deref(),
                                &StoredRdLease {
                                    controller_id,
                                    lease_token: token.to_owned(),
                                },
                            );
                        }
                    } else if is_release_or_disconnect {
                        clear_stored_lease(lease_key.as_deref());
                        if lease_key != host {
                            clear_stored_lease(host.as_deref());
                        }
                    }

                    if let Some(fmt) = screenshot_format {
                        if let Some(b64) = value.get("base64").and_then(Value::as_str) {
                            match base64::engine::general_purpose::STANDARD.decode(b64) {
                                Ok(raw) => {
                                    let frame_id = value.get("frameId").and_then(Value::as_u64);
                                    let dest = match screenshot_out {
                                        Some(p) => Ok(p),
                                        None => default_screenshot_path(fmt, frame_id),
                                    };
                                    match dest
                                        .and_then(|p| write_screenshot_file(&p, &raw).map(|()| p))
                                    {
                                        Ok(path) => {
                                            value["path"] = json!(path.to_string_lossy());
                                            if !screenshot_base64 {
                                                if let Some(obj) = value.as_object_mut() {
                                                    obj.remove("base64");
                                                }
                                            }
                                        }
                                        Err(err) => {
                                            print_err("IO_ERROR", &err, None);
                                            return EXIT_OTHER;
                                        }
                                    }
                                }
                                Err(err) => {
                                    print_err(
                                        "INTERNAL_ERROR",
                                        &format!("failed to decode screenshot payload: {err}"),
                                        None,
                                    );
                                    return EXIT_OTHER;
                                }
                            }
                        }
                    }

                    println!("{value}");
                    EXIT_OK
                }
                Err(error) => {
                    let code = error.code.to_string();
                    if matches!(code.as_str(), "RD_DRIVER_EXPIRED" | "RD_DRIVER_REQUIRED") {
                        clear_stored_lease(lease_key.as_deref());
                        if lease_key != host {
                            clear_stored_lease(host.as_deref());
                        }
                    }
                    print_err(&code, &error.message, error.details);
                    exit_code_for_error(&code)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_core_rd_verbs_and_host_flag() {
        let cmd = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "--host",
            "maho-win",
            "screenshot",
            "--format",
            "jpeg",
            "--quality",
            "85",
            "--max-edge",
            "1280",
            "--crop",
            "0.1,0.2,0.5,0.5",
            "--normalized",
            "--cursor",
        ]))
        .expect("parse screenshot");
        assert!(matches!(
            cmd,
            RdCliCommand::Op {
                host: Some(ref h),
                op: RdAgentOp::Screenshot {
                    format: RdAgentScreenshotFormat::Jpeg,
                    quality: Some(85),
                    max_edge: Some(1280),
                    crop: Some(RdAgentCropRect { normalized: true, .. }),
                    include_cursor: true,
                },
                ..
            } if h == "maho-win"
        ));

        let click = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "click",
            "--x",
            "0.5",
            "--y",
            "0.25",
            "--button",
            "right",
            "--count",
            "2",
            "--normalized",
        ]))
        .expect("parse click");
        assert!(matches!(
            click,
            RdCliCommand::Op {
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::Click {
                        button: RdAgentMouseButton::Right,
                        count: 2,
                        normalized: true,
                        ..
                    },
                    ..
                },
                ..
            }
        ));

        let typed = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "type",
            "--paste",
            "안녕",
            "Ferryx",
        ]))
        .expect("parse type");
        assert!(matches!(
            typed,
            RdCliCommand::Op {
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::TypeText {
                        ref text,
                        paste_mode: true,
                        ..
                    },
                    ..
                },
                ..
            } if text == "안녕 Ferryx"
        ));

        let hotkey = parse_rd_cli(&argv(&["ferryx-cli", "rd", "hotkey", "Command+Space"]))
            .expect("parse hotkey");
        assert!(matches!(
            hotkey,
            RdCliCommand::Op {
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::Hotkey { ref keys },
                    ..
                },
                ..
            } if keys == &vec!["Command".to_string(), "Space".to_string()]
        ));

        let handoff = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "handoff",
            "request",
            "--reason",
            "2FA login",
        ]))
        .expect("parse handoff");
        assert!(matches!(
            handoff,
            RdCliCommand::Op {
                op: RdAgentOp::RequestHelp { ref reason, .. },
                ..
            } if reason == "2FA login"
        ));

        let mcp = parse_rd_cli(&argv(&["ferryx-cli", "rd", "mcp", "--host", "air"]))
            .expect("parse rd mcp");
        assert!(matches!(
            mcp,
            RdCliCommand::McpServe {
                host: Some(ref h),
                ref allowed_apps,
            } if h == "air" && allowed_apps.is_empty()
        ));

        let mcp_scoped = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "mcp",
            "--host",
            "air",
            "--app",
            "Safari",
            "--app=com.apple.Terminal",
            "--app",
            "safari",
        ]))
        .expect("parse rd mcp with repeatable --app");
        assert!(matches!(
            mcp_scoped,
            RdCliCommand::McpServe {
                host: Some(ref h),
                ref allowed_apps,
            } if h == "air"
                && allowed_apps == &vec!["safari".to_owned(), "com.apple.terminal".to_owned()]
        ));

        assert!(parse_rd_cli(&argv(&["ferryx-cli", "rd", "mcp", "--app", "*"])).is_err());
        assert!(parse_rd_cli(&argv(&["ferryx-cli", "rd", "mcp", "--app", "com.apple.*"])).is_err());
        assert!(parse_rd_cli(&argv(&["ferryx-cli", "rd", "mcp", "--app", ""])).is_err());
        assert!(parse_rd_cli(&argv(&["ferryx-cli", "rd", "mcp", "--app"])).is_err());

        assert_eq!(exit_code_for_error(RD_APP_NOT_ALLOWED_CODE), EXIT_REFUSED);

        let parsed_env = parse_rd_allowed_apps_env(Some(r#"["Safari","com.apple.Terminal"]"#))
            .expect("parse json env");
        assert_eq!(
            parsed_env.entries(),
            &["safari".to_owned(), "com.apple.terminal".to_owned()]
        );
        assert!(parse_rd_allowed_apps_env(Some(r#"["*"]"#)).is_err());

        let admin = parse_rd_cli(&argv(&["ferryx-cli", "rd", "mcp", "register", "claude"]))
            .expect("parse rd mcp admin");
        assert!(matches!(admin, RdCliCommand::McpAdmin(_)));
    }

    #[test]
    fn frontmost_app_parsers_and_real_allowlist_enforcement_fail_closed() {
        let mac = parse_macos_frontmost_output("Safari\tcom.apple.Safari\n").unwrap();
        assert_eq!(mac.name.as_deref(), Some("Safari"));
        assert_eq!(mac.bundle_id.as_deref(), Some("com.apple.Safari"));
        assert!(parse_macos_frontmost_output("missing value\tmissing value\n").is_none());
        assert!(parse_macos_frontmost_output("   \n").is_none());

        let hypr = parse_hyprctl_activewindow_json(
            r#"{"class":"firefox","initialClass":"org.mozilla.firefox","title":"Docs"}"#,
        )
        .unwrap();
        assert_eq!(hypr.name.as_deref(), Some("firefox"));
        assert_eq!(hypr.bundle_id.as_deref(), Some("org.mozilla.firefox"));
        assert!(parse_hyprctl_activewindow_json("{}").is_none());

        let xprop = parse_xprop_wm_class(r#"WM_CLASS(STRING) = "code", "Code""#).unwrap();
        assert_eq!(xprop.process_name.as_deref(), Some("code"));
        assert_eq!(xprop.name.as_deref(), Some("Code"));
        assert!(parse_xprop_wm_class("WM_CLASS:  not found.").is_none());

        let win = parse_windows_foreground_output("notepad\tUntitled - Notepad\r\n").unwrap();
        assert_eq!(win.process_name.as_deref(), Some("notepad"));
        assert_eq!(win.window_title.as_deref(), Some("Untitled - Notepad"));
        assert!(parse_windows_foreground_output("").is_none());

        let allowlist = AppAllowlist::parse(["Safari"]).unwrap();
        let click = RdAgentOp::Action {
            action: RdAgentInputAction::Click {
                x: 0.5,
                y: 0.5,
                button: RdAgentMouseButton::Left,
                count: 1,
                normalized: true,
            },
            lease_token: None,
        };
        // Local matching OS focus -> allowed.
        assert!(enforce_rd_op_allowlist(&allowlist, None, &click, || Some(mac.clone())).is_ok());
        // Local mismatched OS focus -> refused.
        assert_eq!(
            enforce_rd_op_allowlist(&allowlist, None, &click, || Some(
                RdFocusedApp::from_name("Finder")
            ))
            .unwrap_err()
            .code,
            RD_APP_NOT_ALLOWED_CODE
        );
        // Local unknown OS focus -> fails closed.
        assert_eq!(
            enforce_rd_op_allowlist(&allowlist, None, &click, || None)
                .unwrap_err()
                .code,
            RD_APP_NOT_ALLOWED_CODE
        );
        // Remote host with active allowlist -> fails closed without consulting local OS focus.
        for op in [
            click,
            RdAgentOp::ClipboardRead,
            RdAgentOp::ClipboardWrite {
                text: "hi".into(),
                lease_token: None,
            },
            RdAgentOp::SwitchDisplay {
                display_index: 1,
                lease_token: None,
            },
        ] {
            let err = enforce_rd_op_allowlist(&allowlist, Some("maho-win"), &op, || {
                panic!("remote enforcement must not query local OS focus")
            })
            .unwrap_err();
            assert_eq!(err.code, RD_APP_NOT_ALLOWED_CODE);
        }
        // Exempt ops remain allowed on both local and remote hosts without querying local OS focus.
        for exempt in [
            RdAgentOp::Status,
            RdAgentOp::ScreenInfo,
            RdAgentOp::ReleaseAll { lease_token: None },
        ] {
            assert!(enforce_rd_op_allowlist(&allowlist, Some("maho-win"), &exempt, || {
                panic!("exempt op should not query local OS focus")
            })
            .is_ok());
        }
    }

    #[test]
    fn preserves_freeform_flags_supports_double_dash_minus_key_and_unique_host_keys() {
        let typed = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "type",
            "ferryx-cli rd status --json --host prod",
        ]))
        .expect("parse type with flag-like text");
        assert!(matches!(
            typed,
            RdCliCommand::Op {
                host: None,
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::TypeText { ref text, .. },
                    ..
                },
                ..
            } if text == "ferryx-cli rd status --json --host prod"
        ));

        let typed_dd = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "type",
            "--paste",
            "--",
            "--paste",
            "--json",
        ]))
        .expect("parse type after --");
        assert!(matches!(
            typed_dd,
            RdCliCommand::Op {
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::TypeText { ref text, paste_mode: true, .. },
                    ..
                },
                ..
            } if text == "--paste --json"
        ));

        let clip = parse_rd_cli(&argv(&[
            "ferryx-cli",
            "rd",
            "clipboard",
            "write",
            "--",
            "--stdin",
            "--host",
            "prod",
        ]))
        .expect("parse clipboard write after --");
        assert!(matches!(
            clip,
            RdCliCommand::Op {
                host: None,
                op: RdAgentOp::ClipboardWrite { ref text, .. },
                ..
            } if text == "--stdin --host prod"
        ));

        let minus = parse_rd_cli(&argv(&["ferryx-cli", "rd", "key", "-"]))
            .expect("parse literal minus key");
        assert!(matches!(
            minus,
            RdCliCommand::Op {
                op: RdAgentOp::Action {
                    action: RdAgentInputAction::KeyPress { ref key, .. },
                    ..
                },
                ..
            } if key == "-"
        ));

        let default_shot = parse_rd_cli(&argv(&["ferryx-cli", "rd", "screenshot"]))
            .expect("parse default screenshot");
        assert!(matches!(
            default_shot,
            RdCliCommand::Op {
                op: RdAgentOp::Screenshot {
                    format: RdAgentScreenshotFormat::Jpeg,
                    ..
                },
                ..
            }
        ));

        assert_ne!(
            sanitize_host_key(Some("host.1")),
            sanitize_host_key(Some("host_1"))
        );
    }

    fn share(words: &[&str]) -> Result<(Option<String>, RdShareOp), String> {
        let args = [&["ferryx-cli", "rd"], words].concat();
        match parse_rd_cli(&argv(&args))? {
            RdCliCommand::Share { host, op, .. } => Ok((host, op)),
            other => panic!("not a share command: {other:?}"),
        }
    }

    #[test]
    fn share_commands_build_the_request_the_daemon_gets() {
        use crate::daemon::protocol::DaemonRequest;
        for (words, expected) in [
            (
                &["share", "issue", "--scope", "watch", "--ttl", "3600"][..],
                json!({"op": {"op": "issue", "label": "", "scope": "watch", "ttlSecs": 3600}}),
            ),
            (
                &[
                    "--host", "air", "share", "issue", "--label", "Alice", "--ttl", "60",
                    "--scope", "control",
                ],
                json!({"host": "air", "op": {"op": "issue", "label": "Alice", "scope": "control", "ttlSecs": 60}}),
            ),
            (&["share", "list", "--json"], json!({"op": {"op": "list"}})),
            (
                &["share", "revoke", "ab12", "--host", "air"],
                json!({"host": "air", "op": {"op": "revoke", "grantId": "ab12"}}),
            ),
            (
                &[
                    "share",
                    "join",
                    "https://view.example/rd#join=ab12.cd34",
                    "--host",
                    "air",
                ],
                json!({"host": "air", "op": {"op": "redeem", "grantId": "ab12", "ticket": "cd34"}}),
            ),
        ] {
            let (host, op) = share(words).unwrap_or_else(|error| panic!("{words:?}: {error}"));
            let mut expected = expected;
            expected["type"] = json!("remoteDesktopShare");
            let request = DaemonRequest::RemoteDesktopShare { host, op };
            assert_eq!(
                serde_json::to_value(request).unwrap(),
                expected,
                "{words:?}"
            );
        }
    }

    #[test]
    fn share_commands_refuse_what_they_cannot_send() {
        for words in [
            &["share"][..],
            &["share", "issue"],
            &["share", "issue", "--scope", "watch"],
            &["share", "issue", "--ttl", "60"],
            &["share", "issue", "--scope", "admin", "--ttl", "60"],
            &["share", "issue", "--scope", "watch", "--ttl", "0"],
            &["share", "issue", "--scope", "watch", "--ttl", "1h"],
            &["share", "list", "--ttl", "60"],
            &["share", "revoke"],
            &["share", "rotate", "ab12"],
            &["share", "join", "#join=ab12.cd34"],
            &["share", "join", "--host", "air"],
            &["share", "join", "#join=ab12", "--host", "air"],
            &["share", "join", "https://view.example/rd", "--host", "air"],
            &["share", "list", "--open"],
            &["share", "open", "ab12"],
            &["share", "open", "--host", "air"],
            &["share", "open", "#join=ab12.cd34", "--host", "air"],
        ] {
            assert!(share(words).is_err(), "{words:?}");
        }
    }

    #[test]
    fn an_issued_share_prints_a_link_that_joins_it() {
        let (_, issue) = share(&["share", "issue", "--scope", "watch", "--ttl", "60"]).unwrap();
        let answer = json!({"grantId": "ab12", "scope": "watch", "ticket": "cd34"});
        let printed = share_output(&issue, answer).unwrap();
        assert_eq!(printed["ok"], true);
        assert_eq!(printed["ticket"], "ab12.cd34");
        assert_eq!(printed["link"], "#join=ab12.cd34");
        for joined_with in ["link", "ticket"] {
            let input = printed[joined_with].as_str().unwrap();
            let (_, op) = share(&["share", "join", input, "--host", "air"]).unwrap();
            assert_eq!(
                op,
                RdShareOp::Redeem {
                    grant_id: "ab12".into(),
                    ticket: "cd34".into()
                }
            );
        }
    }

    #[test]
    fn a_share_opens_when_it_is_joined_or_later() {
        let parse = |words: &[&str]| parse_rd_cli(&argv(&[&["ferryx-cli", "rd"], words].concat()));
        for (words, opens) in [
            (&["share", "join", "ab12.cd34", "--host", "air"][..], false),
            (
                &["share", "join", "ab12.cd34", "--open", "--host", "air"],
                true,
            ),
        ] {
            match parse(words).unwrap() {
                RdCliCommand::Share { open, .. } => assert_eq!(open, opens, "{words:?}"),
                other => panic!("{words:?}: {other:?}"),
            }
        }
        assert_eq!(
            parse(&["share", "open", "ab12", "--host", "air"]).unwrap(),
            RdCliCommand::ShareOpen {
                host: "air".into(),
                grant_id: "ab12".into()
            }
        );
    }

    #[test]
    fn a_joined_share_that_does_not_open_keeps_its_id() {
        let joined = json!({"grantId": "ab12", "scope": "watch", "ok": true});
        let closed = ("BROWSER_CLI_UNAVAILABLE".into(), "not running".into(), None);
        let (code, message, details) = joined_not_opened(joined.clone(), "ab12", closed);
        assert_eq!(exit_code_for_error(&code), EXIT_NOT_FOUND);
        assert!(message.contains("rd share open ab12"));
        assert_eq!(details.unwrap()["share"], joined);
    }

    #[test]
    fn revoking_a_share_that_is_gone_is_not_found() {
        let (_, revoke) = share(&["share", "revoke", "ab12"]).unwrap();
        let (code, _) = share_output(&revoke, json!({"revoked": false})).unwrap_err();
        assert_eq!(exit_code_for_error(code), EXIT_NOT_FOUND);
        assert_eq!(
            share_output(&revoke, json!({"revoked": true})).unwrap()["ok"],
            true
        );
    }
}
