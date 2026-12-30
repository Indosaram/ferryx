//! Chrome DevTools Protocol requests and answers for Chromium (CEF) engine tabs.
//!
//! The engine runs each call through CEF's in-process DevTools message API (no port), so
//! this module only builds request params and reads results (pure, unit tested); the calls
//! themselves live in `browser::cef_engine`. Built where the engine exists (macOS, Windows).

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

/// `Page.captureScreenshot` params for a PNG of the visible page.
pub fn screenshot_params() -> Value {
    json!({ "format": "png", "fromSurface": true })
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
}
