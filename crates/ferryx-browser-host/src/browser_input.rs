//! Pure non-Tauri browser input parsing, color parsing, system target opener, and remote
//! page script builders extracted from `src-tauri/src/ipc/browser.rs`.

use crate::browser::{BrowserAutomationTarget, BrowserError, BrowserManager, LogicalRect};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationSnapshotResult {
    pub elements: Vec<AutomationSnapshotElement>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutomationSnapshotElement {
    pub reference: String,
    pub selector: String,
    pub role: String,
    pub name: String,
    pub tag_name: String,
}

pub const AUTOMATION_SNAPSHOT_SCRIPT: &str = r#"(() => {
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const escape = (value) => CSS.escape(value);
  const selectorFor = (element) => {
    if (element.id) return `#${escape(element.id)}`;
    const segments = [];
    let current = element;
    while (current && current.nodeType === Node.ELEMENT_NODE && segments.length < 8) {
      const tag = current.tagName.toLowerCase();
      const siblings = current.parentElement
        ? Array.from(current.parentElement.children).filter((sibling) => sibling.tagName === current.tagName)
        : [];
      const index = siblings.indexOf(current) + 1;
      segments.unshift(siblings.length > 1 ? `${tag}:nth-of-type(${index})` : tag);
      current = current.parentElement;
    }
    return segments.join(' > ');
  };
  const roleFor = (element) => element.getAttribute('role') || element.tagName.toLowerCase();
  // A password field is named by its label only: never its value or a value attribute a
  // framework mirrored into the DOM.
  const isSecret = (element) => element instanceof HTMLInputElement && element.type === 'password';
  const nameFor = (element) => isSecret(element)
    ? (element.getAttribute('aria-label') || element.getAttribute('placeholder') || 'password')
    : (element.getAttribute('aria-label') || element.getAttribute('title') ||
      element.getAttribute('placeholder') || element.textContent.trim().replace(/\s+/g, ' ').slice(0, 160));
  return JSON.stringify({
    url: location.href,
    title: document.title,
    elements: candidates.slice(0, 200).map((element, index) => ({
      reference: `e${index + 1}`,
      selector: selectorFor(element),
      role: roleFor(element),
      name: nameFor(element).slice(0, 160),
      tagName: element.tagName.toLowerCase(),
    })),
  });
})()"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKeypress {
    pub key: String,
    pub meta_key: bool,
    pub ctrl_key: bool,
    pub alt_key: bool,
    pub shift_key: bool,
}

fn tokenize_keypress(raw: &str) -> Result<Vec<&str>, BrowserError> {
    if raw.is_empty() {
        return Err(BrowserError::AutomationFailed(
            "keypress cannot be empty".into(),
        ));
    }

    if raw == "+" {
        return Ok(vec!["+"]);
    }

    let (prefix, has_trailing_plus) = if let Some(prefix) = raw.strip_suffix("++") {
        (prefix, true)
    } else {
        (raw, false)
    };

    let mut tokens = Vec::new();
    for part in prefix.split('+') {
        if part.is_empty() {
            return Err(BrowserError::AutomationFailed(format!(
                "invalid keypress format: '{raw}'"
            )));
        }
        tokens.push(part);
    }

    if has_trailing_plus {
        tokens.push("+");
    }

    Ok(tokens)
}

pub fn parse_keypress(raw: &str) -> Result<ParsedKeypress, BrowserError> {
    let tokens = tokenize_keypress(raw)?;
    let mut meta_key = false;
    let mut ctrl_key = false;
    let mut alt_key = false;
    let mut shift_key = false;
    let mut base_key: Option<String> = None;

    for token in tokens {
        match token {
            "Meta" => {
                if meta_key {
                    return Err(BrowserError::AutomationFailed(format!(
                        "duplicate modifier 'Meta' in keypress '{raw}'"
                    )));
                }
                meta_key = true;
            }
            "Control" | "Ctrl" => {
                if ctrl_key {
                    return Err(BrowserError::AutomationFailed(format!(
                        "duplicate modifier '{token}' in keypress '{raw}'"
                    )));
                }
                ctrl_key = true;
            }
            "Alt" => {
                if alt_key {
                    return Err(BrowserError::AutomationFailed(format!(
                        "duplicate modifier 'Alt' in keypress '{raw}'"
                    )));
                }
                alt_key = true;
            }
            "Shift" => {
                if shift_key {
                    return Err(BrowserError::AutomationFailed(format!(
                        "duplicate modifier 'Shift' in keypress '{raw}'"
                    )));
                }
                shift_key = true;
            }
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End" | "PageUp"
            | "PageDown" | "Backspace" | "Delete" | "Enter" | "Escape" | "Tab" => {
                if base_key.is_some() {
                    return Err(BrowserError::AutomationFailed(format!(
                        "multiple base keys in keypress '{raw}'"
                    )));
                }
                base_key = Some(token.to_string());
            }
            single if single.chars().count() == 1 => {
                if base_key.is_some() {
                    return Err(BrowserError::AutomationFailed(format!(
                        "multiple base keys in keypress '{raw}'"
                    )));
                }
                base_key = Some(single.to_string());
            }
            unsupported => {
                return Err(BrowserError::AutomationFailed(format!(
                    "unsupported key or modifier '{unsupported}' in keypress '{raw}'"
                )));
            }
        }
    }

    let key = base_key.ok_or_else(|| {
        BrowserError::AutomationFailed(format!("missing base key in keypress '{raw}'"))
    })?;

    Ok(ParsedKeypress {
        key,
        meta_key,
        ctrl_key,
        alt_key,
        shift_key,
    })
}

/// Parses `#rrggbb` (the app theme's CSS background) into opaque RGB bytes.
pub fn parse_hex_rgb(css: &str) -> Option<[u8; 3]> {
    let hex = css.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some([channel(0)?, channel(2)?, channel(4)?])
}

#[cfg(target_os = "windows")]
fn open_windows_target(target: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let mut wide: Vec<u16> = target.encode_wide().collect();
    if wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "open target contains NUL",
        ));
    }
    wide.push(0);
    // SAFETY: all strings are NUL-terminated and live until the synchronous
    // ShellExecuteW call returns. Null optional parameters mean no arguments,
    // no working directory and no owner HWND; the target is never shell syntax.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            [111u16, 112, 101, 110, 0].as_ptr(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    shell_execute_result(result)
}

#[cfg(any(target_os = "windows", test, feature = "test-support"))]
pub fn shell_execute_result(result: isize) -> std::io::Result<()> {
    if result <= 32 {
        return Err(std::io::Error::other(format!(
            "ShellExecuteW failed with code {result}"
        )));
    }
    Ok(())
}

pub fn open_system_target(target: &std::ffi::OsStr) -> Result<(), IpcError> {
    #[cfg(target_os = "windows")]
    {
        open_windows_target(target).map_err(|error| IpcError::internal(error.to_string()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        #[cfg(target_os = "macos")]
        let candidates: &[(&str, &[&str])] = &[("open", &[])];
        // Minimal and sandboxed Linux setups may ship `gio` without `xdg-open`.
        #[cfg(not(target_os = "macos"))]
        let candidates: &[(&str, &[&str])] = &[("xdg-open", &[]), ("gio", &["open"])];
        open_with_first_available(candidates, target)
    }
}

/// Runs the first opener in `candidates` that exists. Only a missing program falls through
/// to the next one; an opener that ran and failed is reported as is.
#[cfg(not(target_os = "windows"))]
pub fn open_with_first_available(
    candidates: &[(&str, &[&str])],
    target: &std::ffi::OsStr,
) -> Result<(), IpcError> {
    let mut missing = Vec::new();
    for (program, args) in candidates {
        match std::process::Command::new(program)
            .args(*args)
            .arg(target)
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                return Err(IpcError::internal(format!(
                    "system opener {program} exited with {status}"
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(*program);
            }
            Err(error) => return Err(IpcError::internal(error.to_string())),
        }
    }
    Err(IpcError::internal(format!(
        "no system opener is installed (tried {})",
        missing.join(", ")
    )))
}

/// The script a remote `click` runs in the page: a recorded reference (`snapshotId` and
/// `mapRevision`), a selector, or a point (`x`/`y`, or `u`/`v` mapped through `captureRect`).
/// A point fenced on a viewport revision that has since changed is a stale frame.
pub fn remote_click_script(
    manager: &BrowserManager,
    browser_id: &str,
    p: &serde_json::Value,
) -> Result<String, super::remote::browser_backend::RemoteBrowserError> {
    use super::remote::browser_backend::RemoteBrowserError;
    // R5-10, R6-6: Point-click viewport revision recheck at execution time (mismatch => BROWSER_STALE_FRAME)
    let (_, _, current_vp_rev) = manager.get_geometry(browser_id).unwrap_or((None, 1.0, 1));
    if let Some(expected_vp) = expected_viewport_revision(p)? {
        if expected_vp != current_vp_rev {
            return Err(RemoteBrowserError::StaleFrame(
                "viewport revision changed since frame capture".into(),
            ));
        }
    }

    manager
        .get_state(browser_id)
        .map_err(|_| RemoteBrowserError::NotFound(browser_id.to_string()))?;

    // R5-11: Reference resolution via snapshotId and mapRevision
    let maybe_ref = p
        .get("reference")
        .or_else(|| p.get("ref"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            if p.get("snapshotId").is_some() || p.get("snapshot_id").is_some() {
                p.get("selector").and_then(|v| v.as_str())
            } else {
                None
            }
        });

    let script = if let Some(ref_str) = maybe_ref {
        let snap_id = p
            .get("snapshotId")
            .or_else(|| p.get("snapshot_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                RemoteBrowserError::InvalidRequest("remote click requires snapshotId".into())
            })?;
        let map_rev = p
            .get("mapRevision")
            .or_else(|| p.get("map_revision"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .ok_or_else(|| {
                RemoteBrowserError::InvalidRequest("remote click requires mapRevision".into())
            })?;
        let selector = manager
            .verify_remote_target(browser_id, snap_id, map_rev, ref_str)
            .map_err(|e| {
                RemoteBrowserError::TargetNotFound(format!("target resolution failed: {e}"))
            })?;
        let sel_json = serde_json::to_string(&selector).unwrap_or_default();
        crate::browser::remote_input::build_selector_click_script(&sel_json)
    } else if let Some(selector) = p.get("selector").and_then(|v| v.as_str()) {
        let sel_json = serde_json::to_string(selector).unwrap_or_default();
        crate::browser::remote_input::build_selector_click_script(&sel_json)
    } else if let (Some(px), Some(py)) = (
        p.get("x").and_then(|n| n.as_f64()),
        p.get("y").and_then(|n| n.as_f64()),
    ) {
        // R5-10: Use the validated capture coordinates from WS fence directly without remapping
        crate::browser::remote_input::build_point_click_script(px, py)
    } else if let (Some(u), Some(v)) = (
        p.get("u").and_then(|n| n.as_f64()),
        p.get("v").and_then(|n| n.as_f64()),
    ) {
        // R5-10: If captureRect was passed from WS fence, use it directly without remapping against current bounds
        let rect = if let Some(c) = p.get("captureRect") {
            LogicalRect {
                x: c.get("x").and_then(|n| n.as_f64()).unwrap_or(0.0),
                y: c.get("y").and_then(|n| n.as_f64()).unwrap_or(0.0),
                width: c.get("width").and_then(|n| n.as_f64()).unwrap_or(1024.0),
                height: c.get("height").and_then(|n| n.as_f64()).unwrap_or(768.0),
            }
        } else {
            let (bounds, _, _) = manager.get_geometry(browser_id).unwrap_or((None, 1.0, 1));
            bounds.unwrap_or(LogicalRect {
                x: 0.0,
                y: 0.0,
                width: 1024.0,
                height: 768.0,
            })
        };
        let pt =
            crate::browser::remote_input::map_point_mainframe(u, v, &rect, false, false, false)
                .map_err(|e| RemoteBrowserError::InvalidRequest(e.to_string()))?;
        crate::browser::remote_input::build_point_click_script(pt.x, pt.y)
    } else {
        return Err(RemoteBrowserError::TargetNotFound(
            "missing click target".into(),
        ));
    };
    Ok(script)
}

/// Records an `AUTOMATION_SNAPSHOT_SCRIPT` evaluation (`result`, its JSON text) as the tab's
/// remote snapshot of document `generation`, and answers the reference catalogue a remote
/// caller then acts on.
pub fn remote_snapshot_result(
    manager: &BrowserManager,
    browser_id: &str,
    generation: u64,
    result: &str,
) -> Result<
    super::remote::browser_backend::BrowserCommandResult,
    super::remote::browser_backend::RemoteBrowserError,
> {
    use super::remote::browser_backend::{BrowserCommandResult, RemoteBrowserError};
    let snapshot_json: String = serde_json::from_str(result).map_err(|error| {
        RemoteBrowserError::ExecutionFailed(format!("invalid snapshot callback result: {error}"))
    })?;
    let snapshot: AutomationSnapshotResult =
        serde_json::from_str(&snapshot_json).map_err(|error| {
            RemoteBrowserError::ExecutionFailed(format!("invalid snapshot response: {error}"))
        })?;
    let targets = snapshot
        .elements
        .iter()
        .map(|element| BrowserAutomationTarget {
            reference: element.reference.clone(),
            selector: element.selector.clone(),
        })
        .collect();
    let (snapshot_id, map_revision) = manager
        .record_remote_snapshot(browser_id, generation, targets)
        .map_err(|e| match e {
            BrowserError::AutomationSnapshotStale => RemoteBrowserError::StaleRef(
                "document generation changed during snapshot capture".into(),
            ),
            other => RemoteBrowserError::ExecutionFailed(other.to_string()),
        })?;
    let elements_catalogue: Vec<serde_json::Value> = snapshot
        .elements
        .iter()
        .map(|element| {
            serde_json::json!({
                "ref": element.reference,
                "role": element.role,
                "name": element.name,
                "tagName": element.tag_name,
            })
        })
        .collect();
    Ok(BrowserCommandResult {
        success: true,
        value: Some(serde_json::json!({
            "snapshotId": snapshot_id,
            "mapRevision": map_revision,
            "mapRevisionString": map_revision.to_string(),
            "documentGeneration": generation.to_string(),
            "elementsCount": elements_catalogue.len(),
            "elements": elements_catalogue,
        })),
    })
}

/// The one mapping from a local browser error onto the remote error surface, by code only:
/// every remote command reports a missing tab, a refused URL, a stale reference or a wait
/// timeout the same way.
pub fn ipc_to_remote(e: IpcError) -> super::remote::browser_backend::RemoteBrowserError {
    use super::remote::browser_backend::RemoteBrowserError;
    match e.code {
        IpcErrorCode::BrowserNotFound
        | IpcErrorCode::WebviewNotFound
        | IpcErrorCode::BrowserTabNotFound => RemoteBrowserError::NotFound(e.message),
        // A refused URL and a stale reference are refusals of this one command, not of the
        // driver lease: each keeps the code the local CLI answers with.
        IpcErrorCode::BrowserUrlSchemeDenied => RemoteBrowserError::SchemeDenied(e.message),
        IpcErrorCode::BrowserStaleRef | IpcErrorCode::BrowserAutomationSnapshotStale => {
            RemoteBrowserError::StaleRef(e.message)
        }
        IpcErrorCode::BrowserUrlInvalid
        | IpcErrorCode::BrowserBoundsInvalid
        | IpcErrorCode::InvalidArgument => RemoteBrowserError::InvalidRequest(e.message),
        IpcErrorCode::BrowserInvalidReference | IpcErrorCode::BrowserAutomationTargetNotFound => {
            RemoteBrowserError::TargetNotFound(e.message)
        }
        IpcErrorCode::BrowserWaitTimeout => RemoteBrowserError::WaitTimeout,
        IpcErrorCode::BrowserHostUnavailable => RemoteBrowserError::Unavailable(e.message),
        // The dialog's type and text ride in the details the local error was built with.
        IpcErrorCode::BrowserDialogBlocking => {
            RemoteBrowserError::dialog_blocking(e.details.as_ref())
        }
        _ => RemoteBrowserError::ExecutionFailed(e.message),
    }
}

/// Reads a point-click's `viewportRevision` fence. A present value that is not a
/// non-negative integer (number or decimal string) is refused rather than skipped.
pub fn expected_viewport_revision(
    p: &serde_json::Value,
) -> Result<Option<u64>, super::remote::browser_backend::RemoteBrowserError> {
    use super::remote::browser_backend::RemoteBrowserError;
    let Some(raw) = p
        .get("viewportRevision")
        .or_else(|| p.get("viewport_revision"))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    raw.as_u64()
        .or_else(|| raw.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .map(Some)
        .ok_or_else(|| {
            RemoteBrowserError::InvalidRequest(format!("invalid viewportRevision: {raw}"))
        })
}

/// Maps a decoded fill/type failure onto the remote error surface.
///
/// `decode_action_result` never yields `ActionDecodeError::Refused` (only the
/// point-click decoder does), so fill shares the click mapping instead of carrying
/// its own unreachable refusal arm; every reachable variant maps identically.
pub fn fill_decode_error_to_remote(
    e: crate::browser::remote_input::ActionDecodeError,
) -> super::remote::browser_backend::RemoteBrowserError {
    point_click_decode_error_to_remote(e)
}

/// Maps a decoded click failure onto the remote error surface by variant only.
pub fn point_click_decode_error_to_remote(
    e: crate::browser::remote_input::ActionDecodeError,
) -> super::remote::browser_backend::RemoteBrowserError {
    use crate::browser::remote_input::ActionDecodeError;
    use super::remote::browser_backend::RemoteBrowserError;
    match e {
        ActionDecodeError::Refused(input_err) => {
            RemoteBrowserError::InputRefused(input_err.explanation())
        }
        ActionDecodeError::NotFound(message) => RemoteBrowserError::TargetNotFound(message),
        ActionDecodeError::Failed(message) | ActionDecodeError::Malformed(message) => {
            RemoteBrowserError::ExecutionFailed(message)
        }
    }
}

pub fn build_fill_script(
    manager: Option<&BrowserManager>,
    browser_id: &str,
    p: &serde_json::Value,
) -> Result<String, super::remote::browser_backend::RemoteBrowserError> {
    use super::remote::browser_backend::RemoteBrowserError;
    let value = p
        .get("value")
        .or_else(|| p.get("text"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let val_json = serde_json::to_string(value).unwrap_or_default();

    let fill_rev = p
        .get("revision")
        .or_else(|| p.get("imeRevision"))
        .or_else(|| p.get("trackedRevision"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
    let rev_json = serde_json::to_string(&fill_rev).unwrap_or_else(|_| "null".into());

    let snap_id = p
        .get("snapshotId")
        .or_else(|| p.get("snapshot_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());

    let raw_ref = p
        .get("reference")
        .or_else(|| p.get("ref"))
        .and_then(|v| v.as_str());

    let raw_selector = p.get("selector").and_then(|v| v.as_str());

    // R6-10: Skip snapshot-reference work for 'active'-element / CSS-selector fills
    // and only resolve snapshot refs when snapshot_id is present.
    let is_active = raw_ref == Some("active")
        || raw_selector == Some("active")
        || (raw_ref.is_none() && raw_selector.is_none() && snap_id.is_none());

    if is_active {
        // Active element fill
        Ok(format!(
            r#"(function() {{
                const el = document.activeElement;
                if (!el || el === document.body) return JSON.stringify({{ ok: false, code: "not_found", error: "no active element to fill" }});
                const trackedRevision = el.__ferryx_tracked_revision !== undefined ? el.__ferryx_tracked_revision : 0;
                const incomingRevision = {rev_json};
                if (incomingRevision !== null && incomingRevision < trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: incoming revision older than tracked" }});
                }}
                if (el.__ferryx_tracked_revision !== undefined && el.__ferryx_tracked_revision !== trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: revision mismatch at mutation boundary" }});
                }}
                if (incomingRevision !== null) {{
                    el.__ferryx_tracked_revision = incomingRevision;
                }} else {{
                    el.__ferryx_tracked_revision = trackedRevision + 1;
                }}
                el.value = {val_json};
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
                return JSON.stringify({{ ok: true }});
            }})()"#
        ))
    } else if let (Some(sid), Some(ref_str)) = (snap_id, raw_ref) {
        // Snapshot-resolved element fill
        let map_rev = p
            .get("mapRevision")
            .or_else(|| p.get("map_revision"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .ok_or_else(|| {
                RemoteBrowserError::InvalidRequest("remote fill requires mapRevision".into())
            })?;
        let mgr =
            manager.ok_or_else(|| RemoteBrowserError::ExecutionFailed("missing manager".into()))?;
        let selector = mgr
            .verify_remote_target(browser_id, sid, map_rev, ref_str)
            .map_err(|e| {
                RemoteBrowserError::TargetNotFound(format!("target resolution failed: {e}"))
            })?;
        let sel_json = serde_json::to_string(&selector).unwrap_or_default();
        Ok(format!(
            r#"(function() {{
                const el = document.querySelector({sel_json});
                if (!el) return JSON.stringify({{ ok: false, code: "not_found", error: "element not found" }});
                const trackedRevision = el.__ferryx_tracked_revision !== undefined ? el.__ferryx_tracked_revision : 0;
                const incomingRevision = {rev_json};
                if (incomingRevision !== null && incomingRevision < trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: incoming revision older than tracked" }});
                }}
                if (el.__ferryx_tracked_revision !== undefined && el.__ferryx_tracked_revision !== trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: revision mismatch at mutation boundary" }});
                }}
                if (incomingRevision !== null) {{
                    el.__ferryx_tracked_revision = incomingRevision;
                }} else {{
                    el.__ferryx_tracked_revision = trackedRevision + 1;
                }}
                el.value = {val_json};
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
                return JSON.stringify({{ ok: true }});
            }})()"#
        ))
    } else if let Some(selector) = raw_selector {
        // CSS-selector element fill (no snapshot ref work)
        let sel_json = serde_json::to_string(selector).unwrap_or_default();
        Ok(format!(
            r#"(function() {{
                const el = document.querySelector({sel_json});
                if (!el) return JSON.stringify({{ ok: false, code: "not_found", error: "element not found" }});
                const trackedRevision = el.__ferryx_tracked_revision !== undefined ? el.__ferryx_tracked_revision : 0;
                const incomingRevision = {rev_json};
                if (incomingRevision !== null && incomingRevision < trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: incoming revision older than tracked" }});
                }}
                if (el.__ferryx_tracked_revision !== undefined && el.__ferryx_tracked_revision !== trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: revision mismatch at mutation boundary" }});
                }}
                if (incomingRevision !== null) {{
                    el.__ferryx_tracked_revision = incomingRevision;
                }} else {{
                    el.__ferryx_tracked_revision = trackedRevision + 1;
                }}
                el.value = {val_json};
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
                return JSON.stringify({{ ok: true }});
            }})()"#
        ))
    } else if raw_ref.is_some() {
        // A snapshot ref without its snapshot cannot be resolved; never retarget the
        // value to whatever element happens to be focused.
        Err(RemoteBrowserError::InvalidRequest(
            "remote fill requires snapshotId".into(),
        ))
    } else {
        // Fallback to active element
        Ok(format!(
            r#"(function() {{
                const el = document.activeElement;
                if (!el || el === document.body) return JSON.stringify({{ ok: false, code: "not_found", error: "no active element to fill" }});
                const trackedRevision = el.__ferryx_tracked_revision !== undefined ? el.__ferryx_tracked_revision : 0;
                const incomingRevision = {rev_json};
                if (incomingRevision !== null && incomingRevision < trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: incoming revision older than tracked" }});
                }}
                if (el.__ferryx_tracked_revision !== undefined && el.__ferryx_tracked_revision !== trackedRevision) {{
                    return JSON.stringify({{ ok: false, error: "fill superseded: revision mismatch at mutation boundary" }});
                }}
                if (incomingRevision !== null) {{
                    el.__ferryx_tracked_revision = incomingRevision;
                }} else {{
                    el.__ferryx_tracked_revision = trackedRevision + 1;
                }}
                el.value = {val_json};
                el.dispatchEvent(new Event("input", {{ bubbles: true }}));
                el.dispatchEvent(new Event("change", {{ bubbles: true }}));
                return JSON.stringify({{ ok: true }});
            }})()"#
        ))
    }
}
