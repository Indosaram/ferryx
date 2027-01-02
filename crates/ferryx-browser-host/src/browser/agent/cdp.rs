//! Chrome DevTools Protocol requests and answers for Chromium (CEF) engine tabs and
//! opt-in loopback external Chrome sessions.
//!
//! Pure request builders and response parsers live here (unit tested on every target OS);
//! in-process CEF calls live in `browser::cef_engine` and opt-in loopback external Chrome
//! calls live in `browser::agent::external_chrome`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::browser::BrowserError;

/// `Runtime.evaluate` params for a page script: the value comes back by value, a returned
/// promise is awaited, and the call counts as a user gesture (as a click in the page would).
pub fn evaluate_params(script: &str) -> Value {
    json!({
        "expression": script,
        "returnByValue": true,
        "awaitPromise": true,
        "userGesture": true,
    })
}

/// Reads a `Runtime.evaluate` result in the shape the system webview reports: the JSON text of
/// the value, or `undefined`. A thrown exception is an automation failure carrying its text.
pub fn evaluate_result(result: &Value) -> Result<String, BrowserError> {
    if let Some(details) = result.get("exceptionDetails") {
        let text = details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("page script threw");
        return Err(BrowserError::AutomationFailed(text.to_string()));
    }
    let remote = result.get("result").ok_or_else(|| {
        BrowserError::AutomationFailed("Runtime.evaluate returned no result".into())
    })?;
    if remote.get("type").and_then(Value::as_str) == Some("undefined") {
        return Ok("undefined".into());
    }
    match remote.get("value") {
        Some(value) => Ok(value.to_string()),
        // A value that cannot be returned by value (a DOM node, a function) reads as null.
        None => Ok("null".into()),
    }
}

/// Whether a DevTools failure means the evaluation context is gone (the page navigated).
pub fn is_lost_context(message: &str) -> bool {
    message.contains("Cannot find context with specified id")
        || message.contains("Execution context was destroyed")
}

/// The `Input.dispatchMouseEvent` calls of one trusted left click at a viewport point:
/// move, press, release (`click_count` 2 for a double click).
pub fn mouse_click_events(x: f64, y: f64, click_count: u32) -> Vec<Value> {
    let mut events = vec![json!({ "type": "mouseMoved", "x": x, "y": y })];
    for count in 1..=click_count.max(1) {
        for (kind, buttons) in [("mousePressed", 1), ("mouseReleased", 0)] {
            events.push(json!({
                "type": kind,
                "x": x,
                "y": y,
                "button": "left",
                "buttons": buttons,
                "clickCount": count,
            }));
        }
    }
    events
}

/// [`mouse_click_events`] for a tab that is `hidden` (another tab or pane is shown over it) or
/// not. Chromium answers the hover move of a hidden widget only after its ~5 s input-ack timeout
/// (WebView2: task-24 probe; the engine: Windows GUI QA r4, 5009-5021 ms), which outlasts every
/// call timeout, while the press and release answer and commit at once. A hidden tab's click is
/// therefore the press/release without the move, so it commits instead of timing out untyped.
pub fn click_events(x: f64, y: f64, click_count: u32, hidden: bool) -> Vec<Value> {
    let mut events = mouse_click_events(x, y, click_count);
    if hidden {
        events.retain(|event| event["type"] != "mouseMoved");
    }
    events
}

/// The page expression read before a trusted click or key on a hidden tab: how many paint
/// timing entries the current document has. A document gets them only once a frame of it was
/// presented, which is also when Chromium stops dropping its input.
///
/// Chromium suppresses clicks and key events in the renderer until the current document has
/// painted, while every `Input.dispatch*` call is still answered `{}`. A hidden tab produces no
/// frames, so a document that loaded or navigated while hidden never paints and its input is a
/// silent no-op: measured on WebView2 (task-29 probe) and on the engine (Windows GUI QA r5, a
/// hidden navigate: click/key `dispatched:true`, `clicks=0`, still unpainted after 5 s), while
/// `Input.insertText` lands. Both engines therefore read this before a hidden tab's click or
/// key and refuse an unpainted document with [`paint_gate`]; showing the tab to let it paint
/// would put it over the one the user sees.
pub const PAINT_PROBE: &str = "performance.getEntriesByType('paint').length";

/// `Runtime.evaluate` params for [`PAINT_PROBE`] in the page's main world.
pub fn paint_probe_params() -> Value {
    json!({ "expression": PAINT_PROBE, "returnByValue": true })
}

/// Whether the document painted, read from the [`paint_probe_params`] result; `None` when the
/// result carries no count (an exception, an unexpected shape).
pub fn painted(result: &Value) -> Option<bool> {
    result
        .pointer("/result/value")
        .and_then(Value::as_u64)
        .map(|entries| entries > 0)
}

/// The commit-or-typed-refusal decision for a trusted click or key on a hidden tab: only a
/// document known to have painted takes the input; an unpainted or unreadable one is the typed
/// `tab_hidden` refusal, decided before any input is sent so nothing can land later.
pub fn paint_gate(painted: Option<bool>) -> Result<(), BrowserError> {
    match painted {
        Some(true) => Ok(()),
        _ => Err(BrowserError::AutomationUnsupported(
            super::limits::AutomationLimit::TabHidden,
        )),
    }
}

/// Key modifiers as CDP encodes them: Alt 1, Control 2, Meta 4, Shift 8.
fn modifiers(keypress: &crate::browser_input::ParsedKeypress) -> u32 {
    u32::from(keypress.alt_key)
        | u32::from(keypress.ctrl_key) << 1
        | u32::from(keypress.meta_key) << 2
        | u32::from(keypress.shift_key) << 3
}

/// The `Input.dispatchKeyEvent` key-down and key-up of one trusted keypress.
pub fn key_events(keypress: &crate::browser_input::ParsedKeypress) -> Vec<Value> {
    let (code, text): (u32, Option<String>) = match keypress.key.as_str() {
        "Enter" => (13, Some("\r".into())),
        "Tab" => (9, None),
        "Escape" => (27, None),
        "Backspace" => (8, None),
        "Delete" => (46, None),
        "ArrowLeft" => (37, None),
        "ArrowUp" => (38, None),
        "ArrowRight" => (39, None),
        "ArrowDown" => (40, None),
        "Home" => (36, None),
        "End" => (35, None),
        "PageUp" => (33, None),
        "PageDown" => (34, None),
        single => {
            let upper = single
                .chars()
                .next()
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or(' ');
            let code = if upper.is_ascii_alphanumeric() {
                u32::from(upper)
            } else {
                0
            };
            (code, Some(single.to_string()))
        }
    };
    // A shortcut (Control/Meta held) types nothing; the page sees only the key.
    let text = text.filter(|_| !keypress.ctrl_key && !keypress.meta_key);
    let modifiers = modifiers(keypress);
    let down_type = if text.is_some() {
        "keyDown"
    } else {
        "rawKeyDown"
    };
    let mut down = json!({
        "type": down_type,
        "key": keypress.key,
        "windowsVirtualKeyCode": code,
        "modifiers": modifiers,
    });
    if let Some(text) = text {
        down["text"] = Value::String(text.clone());
        down["unmodifiedText"] = Value::String(text);
    }
    let up = json!({
        "type": "keyUp",
        "key": keypress.key,
        "windowsVirtualKeyCode": code,
        "modifiers": modifiers,
    });
    vec![down, up]
}

/// Viewport clip rectangle for `Page.captureScreenshot`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenshotClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
}

/// `Page.captureScreenshot` params for a PNG of the visible page.
pub fn screenshot_params() -> Value {
    json!({ "format": "png", "fromSurface": true })
}

/// `Page.captureScreenshot` params with optional full-page capture and element clip rect.
pub fn screenshot_params_with_options(full_page: bool, clip: Option<ScreenshotClip>) -> Value {
    let mut params = screenshot_params();
    if full_page || clip.is_some() {
        params["captureBeyondViewport"] = json!(true);
    }
    if let Some(clip) = clip {
        params["clip"] = json!({
            "x": clip.x.max(0.0),
            "y": clip.y.max(0.0),
            "width": clip.width,
            "height": clip.height,
            "scale": if clip.scale.is_finite() && clip.scale > 0.0 { clip.scale } else { 1.0 },
        });
    }
    params
}

/// `Page.printToPDF` params for paper format, orientation, and background printing.
pub fn print_to_pdf_params(
    format: Option<&str>,
    landscape: bool,
    print_background: bool,
) -> Result<Value, BrowserError> {
    let (paper_width, paper_height) = match format
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("letter") => (8.5, 11.0),
        Some("a4") => (8.27, 11.69),
        Some("a3") => (11.69, 16.54),
        Some("a5") => (5.83, 8.27),
        Some("legal") => (8.5, 14.0),
        Some("tabloid") => (11.0, 17.0),
        Some(other) => {
            return Err(BrowserError::AutomationFailed(format!(
                "unsupported PDF format `{other}`: use Letter, A4, A3, A5, Legal, or Tabloid"
            )));
        }
    };
    Ok(json!({
        "landscape": landscape,
        "printBackground": print_background,
        "paperWidth": paper_width,
        "paperHeight": paper_height,
        "preferCSSPageSize": false,
        "transferMode": "ReturnAsBase64",
    }))
}

/// Decodes a `Page.printToPDF` base64 reply and verifies the PDF magic header.
pub fn decode_pdf_result(result: &Value) -> Result<Vec<u8>, BrowserError> {
    use base64::Engine as _;
    let data = result.get("data").and_then(Value::as_str).ok_or_else(|| {
        BrowserError::AutomationFailed("Page.printToPDF returned no data".into())
    })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| BrowserError::AutomationFailed(format!("PDF data: {error}")))?;
    if !bytes.starts_with(b"%PDF-") {
        return Err(BrowserError::AutomationFailed(
            "Page.printToPDF did not return a PDF document".into(),
        ));
    }
    Ok(bytes)
}

/// `Emulation.setEmulatedMedia` params for CSS media type and media feature overrides.
pub fn emulate_media_params(
    media: Option<&str>,
    color_scheme: Option<&str>,
    reduced_motion: Option<&str>,
    reset: bool,
) -> Result<Value, BrowserError> {
    if reset {
        return Ok(json!({ "media": "", "features": [] }));
    }
    let normalized_media = match media.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "screen" => Some("screen"),
            "print" => Some("print"),
            "none" | "reset" => Some(""),
            other => {
                return Err(BrowserError::AutomationFailed(format!(
                    "unsupported media type `{other}`: use screen or print"
                )));
            }
        },
    };
    let mut features: Vec<Value> = Vec::new();
    if let Some(raw) = color_scheme.map(str::trim).filter(|s| !s.is_empty()) {
        let value = match raw.to_ascii_lowercase().as_str() {
            "light" => "light",
            "dark" => "dark",
            "no-preference" => "no-preference",
            "none" | "auto" | "reset" => "",
            other => {
                return Err(BrowserError::AutomationFailed(format!(
                    "unsupported color-scheme `{other}`: use light, dark, or no-preference"
                )));
            }
        };
        features.push(json!({ "name": "prefers-color-scheme", "value": value }));
    }
    if let Some(raw) = reduced_motion.map(str::trim).filter(|s| !s.is_empty()) {
        let value = match raw.to_ascii_lowercase().as_str() {
            "reduce" => "reduce",
            "no-preference" => "no-preference",
            "none" | "reset" => "",
            other => {
                return Err(BrowserError::AutomationFailed(format!(
                    "unsupported reduced-motion `{other}`: use reduce or no-preference"
                )));
            }
        };
        features.push(json!({ "name": "prefers-reduced-motion", "value": value }));
    }
    if normalized_media.is_none() && features.is_empty() {
        return Err(BrowserError::AutomationFailed(
            "emulate-media requires at least one of media, color-scheme, reduced-motion, or reset"
                .into(),
        ));
    }
    let mut params = serde_json::Map::new();
    if let Some(media) = normalized_media {
        params.insert("media".into(), json!(media));
    }
    params.insert("features".into(), json!(features));
    Ok(Value::Object(params))
}

/// `Page.captureScreenshot` params for a fast direct JPEG of the visible page.
pub fn screenshot_jpeg_params(quality: u8) -> Value {
    json!({
        "format": "jpeg",
        "quality": quality.clamp(1, 100),
        "fromSurface": true,
        "optimizeForSpeed": true,
    })
}

/// Decodes a `Page.captureScreenshot` result into PNG bytes and their pixel size.
pub fn screenshot_png(result: &Value) -> Result<(Vec<u8>, u32, u32), BrowserError> {
    use base64::Engine as _;
    let data = result.get("data").and_then(Value::as_str).ok_or_else(|| {
        BrowserError::AutomationFailed("Page.captureScreenshot returned no data".into())
    })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| BrowserError::AutomationFailed(format!("screenshot data: {error}")))?;
    let (width, height) = png_size(&bytes)
        .ok_or_else(|| BrowserError::AutomationFailed("screenshot is not a PNG".into()))?;
    Ok((bytes, width, height))
}

/// Decodes a `Page.captureScreenshot` result into JPEG bytes and their pixel size.
pub fn screenshot_jpeg(result: &Value) -> Result<(Vec<u8>, u32, u32), BrowserError> {
    use base64::Engine as _;
    let data = result.get("data").and_then(Value::as_str).ok_or_else(|| {
        BrowserError::AutomationFailed("Page.captureScreenshot returned no data".into())
    })?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| BrowserError::AutomationFailed(format!("screenshot data: {error}")))?;
    let (width, height) = jpeg_size(&bytes)
        .ok_or_else(|| BrowserError::AutomationFailed("screenshot is not a JPEG".into()))?;
    Ok((bytes, width, height))
}

/// Width and height from a PNG's IHDR chunk.
fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || !bytes.starts_with(SIGNATURE) || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// Width and height from a JPEG's Start-Of-Frame (SOF) marker segment.
pub(crate) fn jpeg_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i < bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let marker = bytes[i];
        i += 1;
        match marker {
            // Standalone markers without a length payload.
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            // End of Image, Start of Scan, or stuffed zero: SOF always precedes SOS.
            0xD9 | 0xDA | 0x00 => return None,
            _ => {}
        }
        if i + 2 > bytes.len() {
            return None;
        }
        let len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if len < 2 || i + len > bytes.len() {
            return None;
        }
        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof {
            // SOF segment: 2-byte length, 1-byte precision, 2-byte height, 2-byte width.
            if len < 7 {
                return None;
            }
            let height = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]);
            let width = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]);
            return (width > 0 && height > 0).then_some((u32::from(width), u32::from(height)));
        }
        i += len;
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Design-Mode Element Picker (pure CDP helpers + bounded payload parsing + clip screenshot)
// ---------------------------------------------------------------------------------------------

/// Maximum UTF-8 bytes kept for a picked element's `outerHtml`.
pub const MAX_PICKED_OUTER_HTML_BYTES: usize = 8 * 1024;
/// Maximum UTF-8 bytes kept for a picked element's CSS selector.
pub const MAX_PICKED_SELECTOR_BYTES: usize = 512;
/// Maximum UTF-8 bytes kept for any single computed style property name.
pub const MAX_PICKED_STYLE_KEY_BYTES: usize = 64;
/// Maximum UTF-8 bytes kept for any single computed style property value.
pub const MAX_PICKED_STYLE_VALUE_BYTES: usize = 256;
/// Maximum number of computed style entries kept in [`PickedElementPayload`].
pub const MAX_PICKED_STYLE_PROPS: usize = 40;
/// Maximum UTF-8 bytes kept for `pageUrl`.
pub const MAX_PICKED_URL_BYTES: usize = 2048;
/// Maximum UTF-8 bytes kept for `pageTitle`.
pub const MAX_PICKED_TITLE_BYTES: usize = 512;
/// Maximum clip dimension in CSS pixels accepted by [`clip_screenshot_params`].
pub const MAX_CLIP_DIMENSION: f64 = 16_384.0;

/// Key layout, typography, and color computed style properties captured during design-mode pick.
pub const PICKED_COMPUTED_STYLE_PROPS: &[&str] = &[
    // Layout & box model
    "display",
    "position",
    "box-sizing",
    "width",
    "height",
    "margin",
    "padding",
    "gap",
    "flex-direction",
    "justify-content",
    "align-items",
    "grid-template-columns",
    "overflow",
    "z-index",
    // Typography
    "font-family",
    "font-size",
    "font-weight",
    "line-height",
    "letter-spacing",
    "text-align",
    "text-decoration",
    // Color & surface
    "color",
    "background-color",
    "border",
    "border-radius",
    "box-shadow",
    "opacity",
];

/// Viewport-relative CSS pixel bounding rectangle of a picked element.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedBoundingRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Structured, size-bounded design-mode element payload captured through CDP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PickedElementPayload {
    pub selector: String,
    pub tag_name: String,
    pub outer_html: String,
    #[serde(default)]
    pub outer_html_truncated: bool,
    pub computed_styles: BTreeMap<String, String>,
    pub bounding_rect: PickedBoundingRect,
    pub page_url: String,
    pub page_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_pixel_ratio: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_png_base64: Option<String>,
}

/// Truncates `text` to at most `max_bytes` on a valid UTF-8 character boundary.
/// Returns `(truncated_string, was_truncated)`.
fn cap_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// Flattens ASCII control characters (except spaces) out of single-line metadata strings.
fn sanitize_single_line(text: &str, max_bytes: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    cap_utf8_bytes(&collapsed, max_bytes).0
}

fn style_props_js_array() -> String {
    serde_json::to_string(PICKED_COMPUTED_STYLE_PROPS).unwrap_or_else(|_| "[]".into())
}

/// Shared JS helper body (pure expression returning a function `(el) => payload`) that extracts
/// a selector, bounded `outerHtml`, curated `computedStyles`, `boundingRect`, `pageUrl`, and
/// `pageTitle` for one DOM element.
fn element_extract_helper_js() -> String {
    let props = style_props_js_array();
    format!(
        r#"const MAX_HTML = {MAX_PICKED_OUTER_HTML_BYTES};
  const STYLE_PROPS = {props};
  const escIdent = (s) => {{
    if (typeof CSS !== 'undefined' && typeof CSS.escape === 'function') return CSS.escape(s);
    return String(s).replace(/([^a-zA-Z0-9_-])/g, '\\$1');
  }};
  const buildSelector = (el) => {{
    if (!el || el.nodeType !== 1) return '';
    if (el.id) {{
      const byId = '#' + escIdent(el.id);
      try {{
        if (typeof document.querySelectorAll === 'function' && document.querySelectorAll(byId).length === 1) {{
          return byId;
        }}
      }} catch (_) {{}}
    }}
    const parts = [];
    let cur = el;
    let depth = 0;
    while (cur && cur.nodeType === 1 && depth < 6) {{
      const tag = String(cur.tagName || '').toLowerCase();
      if (!tag) break;
      if (cur.id) {{
        parts.unshift(tag + '#' + escIdent(cur.id));
        break;
      }}
      let seg = tag;
      if (cur.classList && cur.classList.length > 0) {{
        const classes = [];
        for (let i = 0; i < cur.classList.length && classes.length < 2; i++) {{
          const cls = String(cur.classList[i] || '').trim();
          if (cls && cls.length <= 40) classes.push('.' + escIdent(cls));
        }}
        seg += classes.join('');
      }}
      const parent = cur.parentElement;
      if (parent && parent.children) {{
        let sameTagIndex = 0;
        let sameTagTotal = 0;
        for (let i = 0; i < parent.children.length; i++) {{
          const sib = parent.children[i];
          if (sib.tagName === cur.tagName) {{
            sameTagTotal++;
            if (sib === cur) sameTagIndex = sameTagTotal;
          }}
        }}
        if (sameTagTotal > 1 && sameTagIndex > 0) {{
          seg += ':nth-of-type(' + sameTagIndex + ')';
        }}
      }}
      parts.unshift(seg);
      if (tag === 'body' || tag === 'html') break;
      cur = parent;
      depth++;
    }}
    return parts.join(' > ').slice(0, {MAX_PICKED_SELECTOR_BYTES});
  }};
  const extractElement = (target) => {{
    const rect = target.getBoundingClientRect();
    const rawHtml = String(target.outerHTML || '');
    const truncated = rawHtml.length > MAX_HTML;
    const outerHtml = truncated ? rawHtml.slice(0, MAX_HTML) : rawHtml;
    const cs = typeof getComputedStyle === 'function' ? getComputedStyle(target) : null;
    const computedStyles = {{}};
    if (cs) {{
      for (let i = 0; i < STYLE_PROPS.length; i++) {{
        const prop = STYLE_PROPS[i];
        const val = typeof cs.getPropertyValue === 'function' ? cs.getPropertyValue(prop) : cs[prop];
        const trimmed = val ? String(val).trim() : '';
        if (trimmed && trimmed !== 'none' && trimmed !== 'normal' && trimmed !== 'auto' && trimmed !== '0px' && trimmed !== 'rgba(0, 0, 0, 0)') {{
          computedStyles[prop] = trimmed.slice(0, {MAX_PICKED_STYLE_VALUE_BYTES});
        }} else if (trimmed && (prop === 'display' || prop === 'position' || prop === 'color' || prop === 'font-size' || prop === 'font-family')) {{
          computedStyles[prop] = trimmed.slice(0, {MAX_PICKED_STYLE_VALUE_BYTES});
        }}
      }}
    }}
    const boundingRect = {{
      x: Number.isFinite(rect.x) ? rect.x : 0,
      y: Number.isFinite(rect.y) ? rect.y : 0,
      width: Number.isFinite(rect.width) ? rect.width : 0,
      height: Number.isFinite(rect.height) ? rect.height : 0,
    }};
    const selector = buildSelector(target) || String(target.tagName || 'div').toLowerCase();
    const tagName = String(target.tagName || '').toLowerCase();
    const pageUrl = typeof location !== 'undefined' && location && location.href ? String(location.href) : '';
    const pageTitle = typeof document !== 'undefined' && typeof document.title === 'string' ? document.title : '';
    return {{
      selector,
      tagName,
      outerHtml,
      outerHTML: outerHtml,
      outerHtmlTruncated: truncated,
      computedStyles,
      css: cs && typeof cs.cssText === 'string' ? cs.cssText.slice(0, MAX_HTML) : '',
      boundingRect,
      rect: boundingRect,
      pageUrl,
      pageTitle,
      devicePixelRatio: (typeof devicePixelRatio === 'number' && Number.isFinite(devicePixelRatio) && devicePixelRatio > 0) ? devicePixelRatio : 1,
    }};
  }};"#
    )
}

/// Pure CDP script that installs an interactive Design-Mode element picker overlay with a
/// clear visual highlight box, floating selector/dimension badge, and Escape-to-cancel.
///
/// When `token` is provided (trusted isolated world), clicking posts `{ v: 1, kind: 'pickReady', token }`
/// through `globalThis.__ferryxWorld.post` and stores the serialized payload on `api.picker.pick`.
pub fn element_picker_arm_script(token: Option<&str>) -> String {
    let extract_js = element_extract_helper_js();
    let token_literal = match token {
        Some(tok) => serde_json::to_string(tok).unwrap_or_else(|_| "null".into()),
        None => "null".to_string(),
    };
    format!(
        r#"(() => {{
  const api = globalThis.__ferryxWorld || (globalThis.__ferryxWorld = {{}});
  const previous = api.picker;
  if (previous && previous.armed && typeof previous.disarm === 'function') previous.disarm();
  {extract_js}
  let overlay = null;
  let badge = null;
  const outlined = {{ el: null, outline: '' }};
  const restoreOutline = () => {{
    if (outlined.el && outlined.el.style) outlined.el.style.outline = outlined.outline;
    outlined.el = null;
  }};
  const removeOverlay = () => {{
    if (overlay && overlay.parentNode) overlay.parentNode.removeChild(overlay);
    if (badge && badge.parentNode) badge.parentNode.removeChild(badge);
    overlay = null;
    badge = null;
  }};
  const ensureOverlay = () => {{
    if (overlay || typeof document.createElement !== 'function') return;
    const host = document.body || document.documentElement;
    if (!host || typeof host.appendChild !== 'function') return;
    overlay = document.createElement('div');
    overlay.setAttribute('data-ferryx-design-picker', 'overlay');
    overlay.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483646;border:2px solid #4c8dff;background:rgba(76,141,255,0.14);border-radius:3px;box-sizing:border-box;transition:all 40ms ease-out;display:none;';
    badge = document.createElement('div');
    badge.setAttribute('data-ferryx-design-picker', 'badge');
    badge.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;background:#111827;color:#f9fafb;font:600 11px/1.3 ui-monospace,SFMono-Regular,Menlo,monospace;padding:2px 6px;border-radius:4px;box-shadow:0 2px 8px rgba(0,0,0,0.35);white-space:nowrap;display:none;';
    host.appendChild(overlay);
    host.appendChild(badge);
  }};
  const highlight = (target) => {{
    if (!target || target === overlay || target === badge) return;
    if (outlined.el && outlined.el !== target) restoreOutline();
    if (target.style) {{
      outlined.outline = target.style.outline || '';
      outlined.el = target;
      target.style.outline = '2px solid #4c8dff';
    }}
    ensureOverlay();
    if (overlay && badge && typeof target.getBoundingClientRect === 'function') {{
      const r = target.getBoundingClientRect();
      overlay.style.display = 'block';
      overlay.style.left = r.left + 'px';
      overlay.style.top = r.top + 'px';
      overlay.style.width = Math.max(0, r.width) + 'px';
      overlay.style.height = Math.max(0, r.height) + 'px';
      const label = buildSelector(target).slice(0, 48) + '  ' + Math.round(r.width) + 'x' + Math.round(r.height) + '  (Esc to cancel)';
      badge.textContent = label;
      badge.style.display = 'block';
      badge.style.left = Math.max(4, Math.min(r.left, (typeof innerWidth === 'number' ? innerWidth : 1200) - 240)) + 'px';
      badge.style.top = (r.top >= 24 ? r.top - 22 : r.bottom + 4) + 'px';
    }}
  }};
  const state = {{ armed: true, token: {token_literal}, pick: null, target: null, cancelled: false }};
  const armedAt = typeof performance !== 'undefined' && typeof performance.now === 'function' ? performance.now() : 0;
  let pressed = false;
  const onOver = (event) => {{
    if (event.isTrusted !== true) return;
    highlight(event.target);
  }};
  const onOut = (event) => {{
    if (outlined.el === event.target) restoreOutline();
  }};
  const onDown = (event) => {{
    if (event.isTrusted === true && event.button === 0 && (event.timeStamp === undefined || event.timeStamp >= armedAt)) {{
      pressed = true;
    }}
  }};
  const onKeyDown = (event) => {{
    if (event.key === 'Escape') {{
      event.preventDefault();
      event.stopPropagation();
      state.cancelled = true;
      state.disarm();
    }}
  }};
  const detach = () => {{
    document.removeEventListener('mouseover', onOver, true);
    document.removeEventListener('mouseout', onOut, true);
    document.removeEventListener('mousedown', onDown, true);
    document.removeEventListener('click', onClick, true);
    document.removeEventListener('keydown', onKeyDown, true);
    restoreOutline();
    removeOverlay();
  }};
  const onClick = (event) => {{
    if (event.isTrusted !== true || !pressed) return;
    pressed = false;
    event.preventDefault();
    event.stopPropagation();
    const target = event.target;
    if (!target || target.nodeType !== 1) return;
    state.target = target;
    state.pick = JSON.stringify(extractElement(target));
    if (state.token && typeof api.post === 'function') {{
      if (api.post({{ v: 1, kind: 'pickReady', token: state.token }})) {{
        detach();
        state.armed = false;
      }}
    }} else {{
      detach();
      state.armed = false;
    }}
  }};
  state.disarm = () => {{
    detach();
    state.armed = false;
    state.pick = null;
    state.target = null;
  }};
  document.addEventListener('mouseover', onOver, true);
  document.addEventListener('mouseout', onOut, true);
  document.addEventListener('mousedown', onDown, true);
  document.addEventListener('click', onClick, true);
  document.addEventListener('keydown', onKeyDown, true);
  api.picker = state;
  return 'armed';
}})()"#
    )
}

/// Pure CDP script installing the interactive Design-Mode element picker (no binding token).
pub fn element_picker_script() -> String {
    element_picker_arm_script(None)
}

/// Pure CDP script tearing down any active Design-Mode element picker overlay and listeners.
pub fn element_picker_cancel_script() -> &'static str {
    r#"(() => {
  const api = globalThis.__ferryxWorld;
  const picker = api ? api.picker : null;
  if (picker && typeof picker.disarm === 'function') picker.disarm();
  if (api) api.picker = null;
  if (typeof document !== 'undefined' && typeof document.querySelectorAll === 'function') {
    document.querySelectorAll('[data-ferryx-design-picker]').forEach((node) => {
      if (node.parentNode) node.parentNode.removeChild(node);
    });
  }
  return 'cancelled';
})()"#
}

/// Pure CDP script that inspects the DOM element at viewport coordinates `(x, y)` immediately
/// and returns the serialized JSON payload for [`parse_picked_element_payload`].
pub fn element_at_point_script(x: f64, y: f64) -> Result<String, BrowserError> {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return Err(BrowserError::AutomationFailed(
            "element pick coordinates must be finite and non-negative".into(),
        ));
    }
    let extract_js = element_extract_helper_js();
    Ok(format!(
        r#"(() => {{
  {extract_js}
  const target = document.elementFromPoint({x}, {y});
  if (!target || target.nodeType !== 1) return null;
  return JSON.stringify(extractElement(target));
}})()"#
    ))
}

/// Parses and strictly bounds a picked element payload returned by [`element_picker_script`],
/// [`element_picker_arm_script`], or [`element_at_point_script`] (as raw JSON or double-encoded
/// `Runtime.evaluate` string output).
pub fn parse_picked_element_payload(raw: &str) -> Result<PickedElementPayload, BrowserError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        return Err(BrowserError::AutomationFailed(
            "no element was picked".into(),
        ));
    }
    let value: Value = serde_json::from_str(trimmed)
        .map_err(|e| BrowserError::AutomationFailed(format!("invalid picked element JSON: {e}")))?;
    let object = match value {
        Value::String(inner) => {
            let inner_trimmed = inner.trim();
            if inner_trimmed.is_empty() || inner_trimmed == "null" {
                return Err(BrowserError::AutomationFailed(
                    "no element was picked".into(),
                ));
            }
            serde_json::from_str::<Value>(inner_trimmed).map_err(|e| {
                BrowserError::AutomationFailed(format!("invalid nested picked element JSON: {e}"))
            })?
        }
        other => other,
    };
    let map = object.as_object().ok_or_else(|| {
        BrowserError::AutomationFailed("picked element payload must be a JSON object".into())
    })?;

    let raw_outer_html = map
        .get("outerHtml")
        .or_else(|| map.get("outerHTML"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            BrowserError::AutomationFailed("picked element payload missing outerHtml".into())
        })?;

    let (outer_html, was_capped_here) = cap_utf8_bytes(raw_outer_html, MAX_PICKED_OUTER_HTML_BYTES);
    let reported_truncated = map
        .get("outerHtmlTruncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outer_html_truncated = was_capped_here || reported_truncated;

    let inferred_tag = outer_html
        .trim_start()
        .strip_prefix('<')
        .map(|rest| {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                .unwrap_or(rest.len());
            rest[..end].to_ascii_lowercase()
        })
        .unwrap_or_default();

    let raw_tag = map
        .get("tagName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or(inferred_tag);
    if raw_tag.is_empty() {
        return Err(BrowserError::AutomationFailed(
            "picked element payload missing tagName".into(),
        ));
    }
    let tag_name = sanitize_single_line(&raw_tag, 64);

    let raw_selector = map
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&tag_name);
    let selector = sanitize_single_line(raw_selector, MAX_PICKED_SELECTOR_BYTES);

    let rect_val = map
        .get("boundingRect")
        .or_else(|| map.get("rect"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            BrowserError::AutomationFailed("picked element payload missing boundingRect".into())
        })?;
    let read_finite = |key: &str| -> Result<f64, BrowserError> {
        let num = rect_val.get(key).and_then(Value::as_f64).ok_or_else(|| {
            BrowserError::AutomationFailed(format!("boundingRect missing numeric '{key}'"))
        })?;
        if !num.is_finite() {
            return Err(BrowserError::AutomationFailed(format!(
                "boundingRect '{key}' is not finite"
            )));
        }
        Ok(num)
    };
    let bounding_rect = PickedBoundingRect {
        x: read_finite("x")?,
        y: read_finite("y")?,
        width: read_finite("width")?,
        height: read_finite("height")?,
    };
    if bounding_rect.width < 0.0 || bounding_rect.height < 0.0 {
        return Err(BrowserError::AutomationFailed(
            "boundingRect dimensions cannot be negative".into(),
        ));
    }

    let mut computed_styles = BTreeMap::new();
    if let Some(styles_obj) = map.get("computedStyles").and_then(Value::as_object) {
        for (raw_key, raw_val) in styles_obj {
            if computed_styles.len() >= MAX_PICKED_STYLE_PROPS {
                break;
            }
            let Some(val_str) = raw_val.as_str() else {
                continue;
            };
            let key = sanitize_single_line(raw_key, MAX_PICKED_STYLE_KEY_BYTES);
            let val = sanitize_single_line(val_str, MAX_PICKED_STYLE_VALUE_BYTES);
            if !key.is_empty() && !val.is_empty() {
                computed_styles.insert(key, val);
            }
        }
    }

    let page_url = map
        .get("pageUrl")
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line(s, MAX_PICKED_URL_BYTES))
        .unwrap_or_default();
    let page_title = map
        .get("pageTitle")
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line(s, MAX_PICKED_TITLE_BYTES))
        .unwrap_or_default();
    let device_pixel_ratio = map
        .get("devicePixelRatio")
        .and_then(Value::as_f64)
        .filter(|dpr| dpr.is_finite() && *dpr > 0.0 && *dpr <= 8.0);
    let element_ref = map
        .get("elementRef")
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line(s, 128))
        .filter(|s| !s.is_empty());
    let screenshot_png_base64 = map
        .get("screenshotPngBase64")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(PickedElementPayload {
        selector,
        tag_name,
        outer_html,
        outer_html_truncated,
        computed_styles,
        bounding_rect,
        page_url,
        page_title,
        device_pixel_ratio,
        element_ref,
        screenshot_png_base64,
    })
}

/// `Page.captureScreenshot` params for a cropped PNG covering `rect` at `scale = 1.0`.
///
/// Clamps a partially off-screen negative origin `(x < 0 or y < 0)` into the viewport while
/// reducing the clipped width/height to the visible portion, and refuses empty or non-finite
/// rects.
pub fn clip_screenshot_params(rect: &PickedBoundingRect) -> Result<Value, BrowserError> {
    clip_screenshot_params_with_scale(rect, 1.0)
}

/// [`clip_screenshot_params`] with an explicit CDP `Viewport.scale` clamped to `0.25..=4.0`.
pub fn clip_screenshot_params_with_scale(
    rect: &PickedBoundingRect,
    scale: f64,
) -> Result<Value, BrowserError> {
    if !rect.x.is_finite()
        || !rect.y.is_finite()
        || !rect.width.is_finite()
        || !rect.height.is_finite()
    {
        return Err(BrowserError::AutomationFailed(
            "screenshot clip rect must contain finite numbers".into(),
        ));
    }
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return Err(BrowserError::AutomationFailed(
            "screenshot clip rect must have positive width and height".into(),
        ));
    }
    let clamped_x = rect.x.max(0.0);
    let clamped_y = rect.y.max(0.0);
    let right = rect.x + rect.width;
    let bottom = rect.y + rect.height;
    let visible_width = (right - clamped_x).min(MAX_CLIP_DIMENSION);
    let visible_height = (bottom - clamped_y).min(MAX_CLIP_DIMENSION);
    if visible_width <= 0.0 || visible_height <= 0.0 {
        return Err(BrowserError::AutomationFailed(
            "screenshot clip rect is completely outside the viewport".into(),
        ));
    }
    let clamped_scale = if scale.is_finite() {
        scale.clamp(0.25, 4.0)
    } else {
        1.0
    };
    Ok(json!({
        "format": "png",
        "fromSurface": true,
        "clip": {
            "x": clamped_x,
            "y": clamped_y,
            "width": visible_width,
            "height": visible_height,
            "scale": clamped_scale,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser_input::parse_keypress;

    #[test]
    fn evaluate_results_read_like_the_system_webview() {
        assert_eq!(
            evaluate_result(&json!({"result": {"type": "string", "value": "{\"a\":1}"}})).unwrap(),
            "\"{\\\"a\\\":1}\""
        );
        assert_eq!(
            evaluate_result(&json!({"result": {"type": "boolean", "value": true}})).unwrap(),
            "true"
        );
        assert_eq!(
            evaluate_result(&json!({"result": {"type": "undefined"}})).unwrap(),
            "undefined"
        );
        assert_eq!(
            evaluate_result(&json!({"result": {"type": "object", "subtype": "node"}})).unwrap(),
            "null"
        );
        let thrown = json!({
            "result": {"type": "object"},
            "exceptionDetails": {"text": "Uncaught", "exception": {"description": "Error: element disappeared"}}
        });
        assert_eq!(
            evaluate_result(&thrown),
            Err(BrowserError::AutomationFailed(
                "Error: element disappeared".into()
            ))
        );
        assert!(evaluate_result(&json!({})).is_err());
        assert_eq!(evaluate_params("1 + 1")["returnByValue"], true);
    }

    #[test]
    fn a_click_is_a_move_then_press_and_release_and_a_lost_context_is_recognized() {
        assert!(is_lost_context(
            "Runtime.evaluate: Cannot find context with specified id"
        ));
        assert!(!is_lost_context(
            "Runtime.evaluate timed out in the Chromium engine"
        ));
        let events = mouse_click_events(10.5, 20.0, 2);
        let kinds: Vec<&str> = events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "mouseMoved",
                "mousePressed",
                "mouseReleased",
                "mousePressed",
                "mouseReleased"
            ]
        );
        assert_eq!(events[3]["clickCount"], 2);
        assert_eq!(events[1]["x"], 10.5);
    }

    #[test]
    fn keypresses_map_to_trusted_key_events() {
        let enter = key_events(&parse_keypress("Enter").unwrap());
        assert_eq!(enter[0]["type"], "keyDown");
        assert_eq!(enter[0]["text"], "\r");
        assert_eq!(enter[0]["windowsVirtualKeyCode"], 13);
        assert_eq!(enter[1]["type"], "keyUp");

        let select_all = key_events(&parse_keypress("Meta+a").unwrap());
        assert_eq!(select_all[0]["type"], "rawKeyDown");
        assert_eq!(select_all[0]["modifiers"], 4);
        assert_eq!(select_all[0]["windowsVirtualKeyCode"], u32::from(b'A'));
        assert!(select_all[0].get("text").is_none());

        let shifted = key_events(&parse_keypress("Control+Shift+ArrowRight").unwrap());
        assert_eq!(shifted[0]["modifiers"], 2 | 8);
        assert_eq!(shifted[0]["windowsVirtualKeyCode"], 39);
    }

    #[test]
    fn screenshots_decode_to_png_bytes_with_their_size() {
        use base64::Engine as _;
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let (bytes, width, height) = screenshot_png(&json!({ "data": data })).unwrap();
        assert_eq!((bytes, width, height), (png, 640, 480));
        assert!(screenshot_png(&json!({ "data": "aGVsbG8=" })).is_err());
        assert!(screenshot_png(&json!({})).is_err());
        assert_eq!(screenshot_params()["format"], "png");
    }

    #[test]
    fn jpeg_screenshots_parse_sof_dimensions_and_reject_malformed_data() {
        use base64::Engine as _;

        // Minimal baseline SOF0 JPEG with a preceding APP0 segment and 0xFF padding before SOF0.
        let mut baseline = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0 (len=4)
            0xFF, 0xFF, 0xC0, 0x00, 0x0B, 0x08, // padded SOF0 (len=11, precision=8)
        ];
        baseline.extend_from_slice(&800u16.to_be_bytes()); // height
        baseline.extend_from_slice(&1280u16.to_be_bytes()); // width
        baseline.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]); // 1 component
        baseline.extend_from_slice(&[0xFF, 0xD9]); // EOI

        let data = base64::engine::general_purpose::STANDARD.encode(&baseline);
        let (bytes, width, height) = screenshot_jpeg(&json!({ "data": data })).unwrap();
        assert_eq!((bytes, width, height), (baseline, 1280, 800));

        // Progressive SOF2 (0xC2) after a DHT (0xC4, must NOT be mistaken for SOF).
        let mut progressive = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xC4, 0x00, 0x04, 0x00, 0x00, // DHT (len=4)
            0xFF, 0xC2, 0x00, 0x0B, 0x08, // SOF2 (len=11)
        ];
        progressive.extend_from_slice(&1600u16.to_be_bytes()); // height
        progressive.extend_from_slice(&2560u16.to_be_bytes()); // width
        progressive.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        assert_eq!(jpeg_size(&progressive), Some((2560, 1600)));

        // Malformed / truncated / zero-dimension / non-JPEG cases.
        assert_eq!(jpeg_size(&[]), None);
        assert_eq!(jpeg_size(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
        assert_eq!(jpeg_size(&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02]), None);
        assert_eq!(
            jpeg_size(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x07, 0x08, 0x00, 0x00, 0x00, 0x10]),
            None
        );
        assert!(screenshot_jpeg(&json!({ "data": "aGVsbG8=" })).is_err());
        assert!(screenshot_jpeg(&json!({})).is_err());

        // Quality clamping in screenshot_jpeg_params.
        assert_eq!(screenshot_jpeg_params(0)["quality"], 1);
        assert_eq!(screenshot_jpeg_params(70)["format"], "jpeg");
        assert_eq!(screenshot_jpeg_params(70)["quality"], 70);
        assert_eq!(screenshot_jpeg_params(70)["optimizeForSpeed"], true);
        assert_eq!(screenshot_jpeg_params(150)["quality"], 100);
    }

    #[test]
    fn element_picker_scripts_include_highlight_esc_cancel_and_fields() {
        let script = element_picker_script();
        assert!(script.contains("data-ferryx-design-picker"));
        assert!(script.contains("Escape"));
        assert!(script.contains("isTrusted"));
        assert!(script.contains("computedStyles"));
        assert!(script.contains("boundingRect"));
        assert!(script.contains("pageUrl"));
        assert!(script.contains("pageTitle"));
        assert!(script.contains("removeEventListener"));

        let armed = element_picker_arm_script(Some("tok-abc"));
        assert!(armed.contains("\"tok-abc\""));
        assert!(armed.contains("pickReady"));

        let cancel = element_picker_cancel_script();
        assert!(cancel.contains("picker.disarm"));
        assert!(cancel.contains("data-ferryx-design-picker"));

        let at_point = element_at_point_script(42.5, 100.0).unwrap();
        assert!(at_point.contains("document.elementFromPoint(42.5, 100)"));
        assert!(element_at_point_script(-1.0, 10.0).is_err());
        assert!(element_at_point_script(f64::NAN, 10.0).is_err());
    }

    #[test]
    fn parse_picked_element_payload_reads_fields_and_unwraps_double_encoded_json() {
        let inner = json!({
            "selector": "main > button.primary",
            "tagName": "BUTTON",
            "outerHtml": "<button class=\"primary\">Save</button>",
            "computedStyles": {
                "display": "inline-flex",
                "color": "rgb(255, 255, 255)",
                "font-size": "14px"
            },
            "boundingRect": { "x": 12.5, "y": 40.0, "width": 120.0, "height": 36.0 },
            "pageUrl": "https://app.example.com/settings",
            "pageTitle": "Settings — Example",
            "devicePixelRatio": 2.0,
            "elementRef": "d1.42"
        });
        // As returned directly from cdp::evaluate_result for a JSON.stringify(...) expression.
        let double_encoded = serde_json::to_string(&inner.to_string()).unwrap();
        let parsed = parse_picked_element_payload(&double_encoded).unwrap();
        assert_eq!(parsed.selector, "main > button.primary");
        assert_eq!(parsed.tag_name, "button");
        assert_eq!(parsed.outer_html, "<button class=\"primary\">Save</button>");
        assert!(!parsed.outer_html_truncated);
        assert_eq!(
            parsed.computed_styles.get("display").map(String::as_str),
            Some("inline-flex")
        );
        assert_eq!(
            parsed.computed_styles.get("font-size").map(String::as_str),
            Some("14px")
        );
        assert_eq!(
            parsed.bounding_rect,
            PickedBoundingRect {
                x: 12.5,
                y: 40.0,
                width: 120.0,
                height: 36.0
            }
        );
        assert_eq!(parsed.page_url, "https://app.example.com/settings");
        assert_eq!(parsed.page_title, "Settings — Example");
        assert_eq!(parsed.device_pixel_ratio, Some(2.0));
        assert_eq!(parsed.element_ref.as_deref(), Some("d1.42"));
    }

    #[test]
    fn parse_picked_element_payload_enforces_html_style_and_metadata_size_caps() {
        // Multi-byte UTF-8 HTML exceeding MAX_PICKED_OUTER_HTML_BYTES must cap cleanly on a char boundary.
        let huge_html = format!("<div>{}</div>", "한".repeat(MAX_PICKED_OUTER_HTML_BYTES));
        let mut styles = serde_json::Map::new();
        for idx in 0..(MAX_PICKED_STYLE_PROPS + 15) {
            styles.insert(
                format!("prop-{idx:02}"),
                Value::String(format!(
                    "{}\n\t{}",
                    "x".repeat(MAX_PICKED_STYLE_VALUE_BYTES + 40),
                    "tail"
                )),
            );
        }
        let raw = json!({
            "selector": format!("div.{}", "a".repeat(MAX_PICKED_SELECTOR_BYTES + 100)),
            "tagName": "DIV",
            "outerHtml": huge_html,
            "computedStyles": styles,
            "boundingRect": { "x": 0.0, "y": 0.0, "width": 200.0, "height": 100.0 },
            "pageUrl": format!("https://example.com/{}", "p".repeat(MAX_PICKED_URL_BYTES + 100)),
            "pageTitle": format!("Title\r\n{}", "t".repeat(MAX_PICKED_TITLE_BYTES + 100)),
        })
        .to_string();

        let parsed = parse_picked_element_payload(&raw).unwrap();
        assert!(parsed.outer_html_truncated);
        assert!(parsed.outer_html.len() <= MAX_PICKED_OUTER_HTML_BYTES);
        assert!(parsed.selector.len() <= MAX_PICKED_SELECTOR_BYTES);
        assert_eq!(parsed.computed_styles.len(), MAX_PICKED_STYLE_PROPS);
        for (k, v) in &parsed.computed_styles {
            assert!(k.len() <= MAX_PICKED_STYLE_KEY_BYTES);
            assert!(v.len() <= MAX_PICKED_STYLE_VALUE_BYTES);
            assert!(!v.contains('\n') && !v.contains('\t'));
        }
        assert!(parsed.page_url.len() <= MAX_PICKED_URL_BYTES);
        assert!(parsed.page_title.len() <= MAX_PICKED_TITLE_BYTES);
        assert!(!parsed.page_title.contains('\r') && !parsed.page_title.contains('\n'));
    }

    #[test]
    fn parse_picked_element_payload_rejects_empty_and_malformed_inputs() {
        assert!(parse_picked_element_payload("").is_err());
        assert!(parse_picked_element_payload("null").is_err());
        assert!(parse_picked_element_payload("undefined").is_err());
        assert!(parse_picked_element_payload("{}").is_err());
        assert!(parse_picked_element_payload(r#"{"outerHtml":"<div></div>"}"#).is_err());
        assert!(parse_picked_element_payload(
            r#"{"outerHtml":"<div></div>","boundingRect":{"x":0,"y":0,"width":-5,"height":10}}"#
        )
        .is_err());
    }

    #[test]
    fn clip_screenshot_params_builds_valid_clip_and_clamps_partially_offscreen_rects() {
        let normal = PickedBoundingRect {
            x: 16.0,
            y: 24.0,
            width: 300.0,
            height: 120.0,
        };
        let params = clip_screenshot_params(&normal).unwrap();
        assert_eq!(params["format"], "png");
        assert_eq!(params["fromSurface"], true);
        assert_eq!(params["clip"]["x"], 16.0);
        assert_eq!(params["clip"]["y"], 24.0);
        assert_eq!(params["clip"]["width"], 300.0);
        assert_eq!(params["clip"]["height"], 120.0);
        assert_eq!(params["clip"]["scale"], 1.0);

        // Partially offscreen top-left clamps origin to 0 and shrinks width/height to visible area.
        let partial = PickedBoundingRect {
            x: -10.0,
            y: -20.0,
            width: 50.0,
            height: 45.0,
        };
        let clamped = clip_screenshot_params_with_scale(&partial, 2.0).unwrap();
        assert_eq!(clamped["clip"]["x"], 0.0);
        assert_eq!(clamped["clip"]["y"], 0.0);
        assert_eq!(clamped["clip"]["width"], 40.0);
        assert_eq!(clamped["clip"]["height"], 25.0);
        assert_eq!(clamped["clip"]["scale"], 2.0);

        // Completely offscreen, zero-sized, or NaN rects are rejected.
        assert!(clip_screenshot_params(&PickedBoundingRect {
            x: -100.0,
            y: 0.0,
            width: 50.0,
            height: 50.0,
        })
        .is_err());
        assert!(clip_screenshot_params(&PickedBoundingRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 20.0,
        })
        .is_err());
        assert!(clip_screenshot_params(&PickedBoundingRect {
            x: f64::NAN,
            y: 0.0,
            width: 20.0,
            height: 20.0,
        })
        .is_err());
    }

    #[test]
    fn screenshot_options_pdf_and_emulate_media_params_build_and_validate() {
        use base64::Engine as _;

        let full = screenshot_params_with_options(true, None);
        assert_eq!(full["captureBeyondViewport"], true);
        assert!(full.get("clip").is_none());

        let clipped = screenshot_params_with_options(
            false,
            Some(ScreenshotClip {
                x: -4.0,
                y: 12.5,
                width: 200.0,
                height: 80.0,
                scale: 1.0,
            }),
        );
        assert_eq!(clipped["captureBeyondViewport"], true);
        assert_eq!(clipped["clip"]["x"], 0.0);
        assert_eq!(clipped["clip"]["y"], 12.5);
        assert_eq!(clipped["clip"]["scale"], 1.0);

        let pdf = print_to_pdf_params(Some("A4"), true, false).expect("A4 valid");
        assert_eq!(pdf["landscape"], true);
        assert_eq!(pdf["printBackground"], false);
        assert_eq!(pdf["paperWidth"], 8.27);
        assert!(print_to_pdf_params(Some("B99"), false, true).is_err());

        let raw_pdf = b"%PDF-1.4\n%test\n".to_vec();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&raw_pdf);
        assert_eq!(decode_pdf_result(&json!({ "data": encoded })).unwrap(), raw_pdf);
        assert!(decode_pdf_result(&json!({ "data": "aGVsbG8=" })).is_err());

        let media = emulate_media_params(Some("print"), Some("dark"), Some("reduce"), false)
            .expect("valid media");
        assert_eq!(media["media"], "print");
        assert_eq!(media["features"].as_array().unwrap().len(), 2);
        let reset = emulate_media_params(None, None, None, true).expect("reset valid");
        assert_eq!(reset["media"], "");
        assert!(reset["features"].as_array().unwrap().is_empty());
        assert!(emulate_media_params(Some("vr"), None, None, false).is_err());
        assert!(emulate_media_params(None, None, None, false).is_err());
    }
}
