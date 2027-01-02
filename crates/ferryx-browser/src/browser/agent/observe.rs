//! Observe and act through `observe.js`, the page script both engines run (plan C4).
//!
//! A ref names one DOM node (a WeakMap identity inside the page), not a CSS selector that is
//! recomputed at act time, so a replaced node fails as stale instead of the action landing on
//! its replacement. The host keeps, per tab and document generation, each ref's fingerprint
//! (tag, role, name) from the observe that issued it; an act sends that fingerprint along and
//! the page refuses a node that no longer matches. Navigation clears the record with the
//! generation.
//!
//! This module only builds scripts and reads results; `ipc::browser` runs them.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::browser::model::{
    BrowserAutomationAction, BrowserAutomationElement, BrowserAutomationFrame, BrowserWaitCondition,
};

/// Separates a frame key from the in-frame ref: `f3:<doc>.<n>` names node `<doc>.<n>` of the
/// frame the host entered as `f3`. Main-frame refs (and refs of same-origin frames the main
/// observe entered) carry no prefix.
pub const FRAME_REF_SEPARATOR: char = ':';

/// Splits a frame-qualified ref into its frame key and the ref inside that frame.
pub fn split_frame_ref(reference: &str) -> (Option<&str>, &str) {
    match reference.split_once(FRAME_REF_SEPARATOR) {
        Some((frame, inner)) if is_frame_key(frame) => (Some(frame), inner),
        _ => (None, reference),
    }
}

/// `f<n>` with `n` a positive decimal.
pub fn is_frame_key(key: &str) -> bool {
    key.strip_prefix('f').is_some_and(|digits| {
        !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && !digits.starts_with('0')
    })
}

/// The ref an agent sees for `inner` in the frame `frame`.
pub fn frame_ref(frame: &str, inner: &str) -> String {
    format!("{frame}{FRAME_REF_SEPARATOR}{inner}")
}
use crate::browser::BrowserError;

/// The page script; evaluated as `(<source>)(<op>)`.
pub const OBSERVE_SOURCE: &str = include_str!("observe.js");

/// Most elements one observe returns; the snapshot reports `truncated` beyond it.
pub const MAX_OBSERVED_ELEMENTS: u32 = 1000;

/// Window property holding the page's ref store. Random per app run, so page code cannot
/// pre-seed it before the first observe.
fn store_key() -> &'static str {
    static KEY: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| format!("__ferryxAgent{}", uuid::Uuid::new_v4().simple()));
    &KEY
}

/// Every op carries every field (null when unused): the page reads them as plain properties,
/// so a missing one would fall through to whatever the page put on `Object.prototype`.
fn script(mut op: Value) -> String {
    if let Value::Object(fields) = &mut op {
        fields.insert("key".into(), Value::from(store_key()));
        for name in [
            "isolated",
            "max",
            "ref",
            "expect",
            "action",
            "check",
            "mode",
            "maxChars",
            "selector",
            "showHidden",
            "fullPage",
        ] {
            fields.entry(name).or_insert(Value::Null);
        }
    }
    format!("({OBSERVE_SOURCE})({op})")
}

/// Optional scoping and visibility flags for element and text-mode observes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObserveOptions {
    pub selector: Option<String>,
    pub reference: Option<String>,
    pub expect: Option<String>,
    pub show_hidden: bool,
}

/// The observe script. `isolated` is true where it runs in an isolated world (Chromium engine
/// tabs), so it can use its own globals instead of building a clean realm.
pub fn observe_script(isolated: bool) -> String {
    observe_script_with_options(isolated, &ObserveOptions::default())
}

/// The observe script with optional CSS selector / ref subtree scoping and `show_hidden`.
pub fn observe_script_with_options(isolated: bool, options: &ObserveOptions) -> String {
    script(json!({
        "op": "observe",
        "isolated": isolated,
        "max": MAX_OBSERVED_ELEMENTS,
        "selector": options.selector,
        "ref": options.reference,
        "expect": options.expect,
        "showHidden": options.show_hidden,
    }))
}

/// Most characters a text-mode observe returns by default, and the most a caller may ask for.
pub const DEFAULT_TEXT_CHARS: u32 = 20_000;
pub const MAX_TEXT_CHARS: u32 = 200_000;

/// The text-mode observe: the page in reading order (headings, landmarks, `[ref] role "name"`
/// lines and visible text), at most `max_chars` characters. Form values are never read.
pub fn observe_text_script(isolated: bool, max_chars: Option<u32>) -> String {
    observe_text_script_with_options(isolated, max_chars, &ObserveOptions::default())
}

/// The text-mode observe with optional CSS selector / ref subtree scoping and `show_hidden`.
pub fn observe_text_script_with_options(
    isolated: bool,
    max_chars: Option<u32>,
    options: &ObserveOptions,
) -> String {
    script(json!({
        "op": "observe",
        "mode": "text",
        "isolated": isolated,
        "max": MAX_OBSERVED_ELEMENTS,
        "maxChars": max_chars.unwrap_or(DEFAULT_TEXT_CHARS).clamp(1, MAX_TEXT_CHARS),
        "selector": options.selector,
        "ref": options.reference,
        "expect": options.expect,
        "showHidden": options.show_hidden,
    }))
}

/// Resolves an observed element's bounding rect (in both viewport and document coordinates)
/// along with the live document URL for origin verification.
pub fn rect_script(reference: &str, expect: Option<&str>, isolated: bool) -> String {
    script(json!({
        "op": "rect",
        "isolated": isolated,
        "ref": reference,
        "expect": expect,
    }))
}

/// Draws crisp non-interactive ref badge overlays (`e1`, `e2`, ...) on the page's observed
/// interactive elements inside a dedicated overlay container.
pub fn annotate_script(isolated: bool, full_page: bool) -> String {
    script(json!({
        "op": "annotate",
        "isolated": isolated,
        "max": MAX_OBSERVED_ELEMENTS,
        "fullPage": full_page,
    }))
}

/// Always removes the ref badge overlay container created by [`annotate_script`].
pub fn clear_annotations_script(isolated: bool) -> String {
    script(json!({
        "op": "clearAnnotations",
        "isolated": isolated,
    }))
}

/// Runs the bounded layout check (5,000 elements / 10 results per list) inside the page.
pub fn check_layout_script(isolated: bool) -> String {
    script(json!({
        "op": "checkLayout",
        "isolated": isolated,
    }))
}

/// Isolated-world-only secret fill script. Returns a zeroized string so the script carrying
/// the resolved secret does not linger in heap memory after evaluation.
pub fn secret_fill_script(
    reference: &str,
    expect: &str,
    secret_value: &str,
) -> zeroize::Zeroizing<String> {
    zeroize::Zeroizing::new(script(json!({
        "op": "act",
        "isolated": true,
        "ref": reference,
        "expect": expect,
        "action": { "type": "secretFill", "value": secret_value },
    })))
}

/// Isolated-world-only secret type script for an addressed element.
pub fn secret_type_script(
    reference: &str,
    expect: &str,
    secret_value: &str,
) -> zeroize::Zeroizing<String> {
    zeroize::Zeroizing::new(script(json!({
        "op": "act",
        "isolated": true,
        "ref": reference,
        "expect": expect,
        "action": { "type": "secretType", "text": secret_value },
    })))
}

/// Isolated-world-only secret type script for the currently focused element.
pub fn secret_type_focused_script(secret_value: &str) -> zeroize::Zeroizing<String> {
    zeroize::Zeroizing::new(script(json!({
        "op": "secretTypeFocused",
        "isolated": true,
        "action": { "text": secret_value },
    })))
}

/// The page-side form of an action, or `None` for actions that need no element (keypress,
/// window scroll, typing into the focused element), which keep their existing scripts.
fn page_action(action: &BrowserAutomationAction) -> Option<(&str, Value)> {
    use BrowserAutomationAction as A;
    let (reference, body) = match action {
        A::Click { reference } => (reference, json!({ "type": "click" })),
        A::Dblclick { reference } => (reference, json!({ "type": "dblclick" })),
        A::Hover { reference } => (reference, json!({ "type": "hover" })),
        A::Focus { reference } => (reference, json!({ "type": "focus" })),
        A::Check { reference } => (reference, json!({ "type": "check" })),
        A::Uncheck { reference } => (reference, json!({ "type": "uncheck" })),
        A::ScrollIntoView { reference } => (reference, json!({ "type": "scrollIntoView" })),
        A::Fill { reference, value } => (reference, json!({ "type": "fill", "value": value })),
        A::Select { reference, value } => (reference, json!({ "type": "select", "value": value })),
        A::Scroll {
            reference: Some(reference),
            x,
            y,
        } => (
            reference,
            json!({ "type": "scroll", "x": x.unwrap_or(0), "y": y.unwrap_or(0) }),
        ),
        A::Type {
            reference: Some(reference),
            text,
        } => (reference, json!({ "type": "type", "text": text })),
        A::Keypress { .. }
        | A::Scroll {
            reference: None, ..
        }
        | A::Type {
            reference: None, ..
        }
        | A::Drag { .. } => return None,
    };
    Some((reference.as_str(), body))
}

/// The act script for an element action, bound to the fingerprint the issuing observe recorded.
pub fn act_script(
    action: &BrowserAutomationAction,
    expect: &str,
    isolated: bool,
) -> Option<String> {
    let (reference, body) = page_action(action)?;
    Some(script(json!({
        "op": "act",
        "isolated": isolated,
        "ref": reference,
        "expect": expect,
        "action": body,
    })))
}

/// The script that resolves a ref and returns the viewport point a trusted click lands on
/// (`null` when the element has no box or something else covers it).
pub fn point_script(reference: &str, expect: &str, isolated: bool) -> String {
    element_op_script(reference, expect, isolated, "point")
}

/// One of the element ops trusted input runs before it dispatches (`point`, `credentialCheck`,
/// `focusBind`) in either world: `isolated` false for a system webview tab, where observe.js
/// builds its own clean realm instead of trusting the page's prototypes.
pub fn element_op_script(reference: &str, expect: &str, isolated: bool, op: &str) -> String {
    script(json!({
        "op": "act",
        "isolated": isolated,
        "ref": reference,
        "expect": expect,
        "action": { "type": op },
    }))
}

/// Checks the same ref as a trusted type action before inserting text through CDP.
pub fn credential_check_script(reference: &str, expect: &str) -> String {
    element_op_script(reference, expect, true, "credentialCheck")
}

pub fn focused_credential_check_script() -> &'static str {
    "(() => { const el = document.activeElement; return JSON.stringify(el && el.matches('input[type=\"password\"]') ? {ok:false,code:'BROWSER_CREDENTIAL_BLOCKED',message:'password fields require `ferryx browser vault`'} : {ok:true}); })()"
}

/// Focuses the addressed element and proves the focus actually landed on it. A page can move
/// the focus in a focus handler, and trusted text insertion writes wherever the focus is, so a
/// write meant for one element must never be dispatched to a different one.
/// Focuses the addressed element and verifies that the page did not move focus elsewhere.
/// Used before trusted text insertion on CEF tabs.
pub fn focus_bind_script(reference: &str, expect: &str) -> String {
    element_op_script(reference, expect, true, "focusBind")
}

/// Evaluates in the isolated world and returns the raw `<input type="file">` DOM element
/// (for CDP `Runtime.evaluate(..., returnByValue: false)` -> `DOM.setFileInputFiles`).
pub fn resolve_file_input_script(reference: &str, expect: &str) -> String {
    script(json!({
        "op": "resolveFileInput",
        "isolated": true,
        "ref": reference,
        "expect": expect,
    }))
}

/// Attaches verified file bytes to an `<input type="file">` via `DataTransfer` (native webview fallback).
pub fn upload_webview_script(
    reference: &str,
    expect: &str,
    name: &str,
    mime: &str,
    base64: &str,
) -> String {
    script(json!({
        "op": "act",
        "isolated": false,
        "ref": reference,
        "expect": expect,
        "action": {
            "type": "upload",
            "name": name,
            "mime": mime,
            "base64": base64,
        },
    }))
}

/// The same action addressing `reference` instead; `None` for an action that addresses no
/// element.
pub fn with_reference(
    action: &BrowserAutomationAction,
    reference: &str,
) -> Option<BrowserAutomationAction> {
    use BrowserAutomationAction as A;
    let mut action = action.clone();
    match &mut action {
        A::Click { reference: target }
        | A::Dblclick { reference: target }
        | A::Hover { reference: target }
        | A::Focus { reference: target }
        | A::Check { reference: target }
        | A::Uncheck { reference: target }
        | A::ScrollIntoView { reference: target }
        | A::Fill {
            reference: target, ..
        }
        | A::Select {
            reference: target, ..
        } => *target = reference.to_string(),
        A::Scroll {
            reference: Some(target),
            ..
        }
        | A::Type {
            reference: Some(target),
            ..
        } => *target = reference.to_string(),
        _ => return None,
    }
    Some(action)
}

/// The ref an action addresses, if any.
pub fn action_reference(action: &BrowserAutomationAction) -> Option<&str> {
    page_action(action).map(|(reference, _)| reference)
}

/// Page check for a postcondition, plus its own timeout when it carries one. Script
/// conditions are refused: an act postcondition never runs caller-supplied code.
pub fn postcondition_script(
    condition: &BrowserWaitCondition,
    isolated: bool,
) -> Result<(String, Option<u64>), BrowserError> {
    let (condition, timeout_ms) = match condition {
        BrowserWaitCondition::WithTimeout { inner, timeout_ms } => {
            (inner.as_ref(), Some(*timeout_ms))
        }
        other => (other, None),
    };
    let (kind, value) = match condition {
        BrowserWaitCondition::Text { text } => ("text", text.as_str()),
        BrowserWaitCondition::Selector { selector } => ("selector", selector.as_str()),
        BrowserWaitCondition::UrlContains { fragment } => ("url", fragment.as_str()),
        BrowserWaitCondition::LoadState { state } => match state.to_ascii_lowercase().as_str() {
            "load" | "complete" => ("load", "complete"),
            "domcontentloaded" | "interactive" => ("load", "interactive"),
            _ => {
                return Err(BrowserError::AutomationFailed(format!(
                    "unsupported postcondition load state {state:?}: use load or domcontentloaded (network idle is not supported)"
                )))
            }
        },
        BrowserWaitCondition::Function { .. } => {
            return Err(BrowserError::AutomationFailed(
                "an act postcondition cannot run a script; use text, selector or url".into(),
            ))
        }
        BrowserWaitCondition::WithTimeout { .. } => {
            return Err(BrowserError::AutomationFailed("a postcondition can carry one timeout".into()))
        }
    };
    let source = script(json!({
        "op": "check",
        "isolated": isolated,
        "check": { "kind": kind, "value": value },
    }));
    Ok((source, timeout_ms))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    ok: bool,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// One observed element as the page reports it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservedElement {
    pub reference: String,
    pub role: String,
    pub name: String,
    pub tag_name: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub checked: Option<bool>,
}

impl ObservedElement {
    /// What the page compares before acting; mirrors `fingerprint` in observe.js (a text box's
    /// own content may name it, so its name is left out).
    pub fn fingerprint(&self) -> String {
        let name = if matches!(self.role.as_str(), "textbox" | "searchbox") {
            ""
        } else {
            &self.name
        };
        format!("{}\n{}\n{}", self.tag_name, self.role, name)
    }

    pub fn into_element(self) -> BrowserAutomationElement {
        BrowserAutomationElement {
            reference: self.reference,
            role: self.role,
            name: self.name,
            tag_name: self.tag_name,
            disabled: self.disabled,
            checked: self.checked,
        }
    }
}

/// One embedded frame as the page reports it. `reason` is read leniently: the page script only
/// ever writes `frame_unsupported`, and anything else a page could put there reads as that.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageFrame {
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub src: String,
    #[serde(default)]
    pub entered: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

impl PageFrame {
    pub fn into_frame(self) -> BrowserAutomationFrame {
        use super::limits::AutomationLimit;
        BrowserAutomationFrame {
            kind: self.kind,
            title: self.title,
            src: self.src,
            entered: self.entered,
            frame: None,
            origin: None,
            reason: self.reason.map(|token| {
                AutomationLimit::from_token(&token).unwrap_or(AutomationLimit::FrameUnsupported)
            }),
        }
    }
}

/// A parsed observe.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub url: String,
    pub title: String,
    pub elements: Vec<ObservedElement>,
    #[serde(default)]
    pub frames: Vec<PageFrame>,
    #[serde(default)]
    pub truncated: bool,
    /// The text-mode page text; empty for an element observe.
    #[serde(default)]
    pub text: String,
}

/// An evaluation result is the JSON text of the script's value; a value that is itself a
/// JSON string (a page that returned text) is unwrapped once.
fn value_of(raw: &str) -> Result<Value, BrowserError> {
    let value: Value = serde_json::from_str(raw.trim())
        .map_err(|error| BrowserError::AutomationFailed(format!("invalid page result: {error}")))?;
    match value {
        Value::String(text) => serde_json::from_str(&text).map_err(|error| {
            BrowserError::AutomationFailed(format!("invalid page result: {error}"))
        }),
        other => Ok(other),
    }
}

fn checked(value: Value) -> Result<Value, BrowserError> {
    let envelope: Envelope = serde_json::from_value(value.clone())
        .map_err(|error| BrowserError::AutomationFailed(format!("invalid page result: {error}")))?;
    if envelope.ok {
        return Ok(value);
    }
    let message = envelope
        .message
        .unwrap_or_else(|| "the page refused the action".into());
    match envelope.code.as_deref() {
        // A ref from another document, a removed or replaced node, or a node that changed
        // identity: the caller must observe again.
        Some("BROWSER_CREDENTIAL_BLOCKED") => Err(BrowserError::Authority(
            super::AuthorityError::CredentialBlocked,
        )),
        Some("stale" | "changed") => Err(BrowserError::AutomationSnapshotStale),
        Some("unknown") => Err(BrowserError::AutomationTargetNotFound(message)),
        _ => Err(BrowserError::AutomationFailed(message)),
    }
}

pub fn parse_observation(raw: &str) -> Result<Observation, BrowserError> {
    serde_json::from_value(checked(value_of(raw)?)?)
        .map_err(|error| BrowserError::AutomationFailed(format!("invalid observe result: {error}")))
}

/// What a `browser read` page script returned, after the page-result envelope is checked. The
/// reader view receives the same shape over IPC.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResult {
    pub url: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub truncated: bool,
    /// The article's author line, when the distiller found one.
    #[serde(default)]
    pub byline: Option<String>,
    /// Whether a main article was found; false for best-effort text and for the DOM format.
    #[serde(default)]
    pub distilled: bool,
    /// Why the content is best-effort (no article found); none for a distilled article.
    #[serde(default)]
    pub note: Option<String>,
}

/// Reads a `browser read` result: the same checked envelope every page script reports through,
/// so a page-controlled `ok:false` surfaces as the typed error, never as content.
pub fn parse_read_result(raw: &str) -> Result<ReadResult, BrowserError> {
    serde_json::from_value(checked(value_of(raw)?)?)
        .map_err(|error| BrowserError::AutomationFailed(format!("invalid read result: {error}")))
}

/// The script that gives the element picked with Ferryx's element picker a ref from the observe
/// store of this world (Chromium engine tabs only, where the picker shares the agent's isolated
/// world). Read its result with [`parse_pick_ref`].
pub fn pick_ref_script() -> String {
    script(json!({ "op": "pickRef", "isolated": true }))
}

/// Reads a pick ref result: the picked element's ref, as an observe would name it.
pub fn parse_pick_ref(raw: &str) -> Result<String, BrowserError> {
    checked(value_of(raw)?)?
        .get("ref")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| BrowserError::AutomationFailed("the pick returned no element ref".into()))
}

/// Reads an act result: `Ok(())` once the page dispatched it.
pub fn parse_act(raw: &str) -> Result<(), BrowserError> {
    checked(value_of(raw)?).map(|_| ())
}

/// Reads a point result: the viewport point, or `None` when a trusted click cannot land.
pub fn parse_point(raw: &str) -> Result<Option<(f64, f64)>, BrowserError> {
    let value = checked(value_of(raw)?)?;
    let point = value.get("point").filter(|point| !point.is_null());
    Ok(point.and_then(|point| Some((point.get("x")?.as_f64()?, point.get("y")?.as_f64()?))))
}

/// Resolved bounding box and live document URL for an element ref.
#[derive(Debug, Clone, PartialEq)]
pub struct ObservedRect {
    pub url: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub page_x: f64,
    pub page_y: f64,
}

/// Reads an element bounding rect result (`op: "rect"`).
pub fn parse_rect(raw: &str) -> Result<ObservedRect, BrowserError> {
    let value = checked(value_of(raw)?)?;
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let rect = value
        .get("rect")
        .ok_or_else(|| BrowserError::AutomationFailed("element rect returned no box".into()))?;
    let num = |k: &str| {
        rect.get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| {
                BrowserError::AutomationFailed(format!("element rect missing finite `{k}`"))
            })
    };
    let width = num("width")?;
    let height = num("height")?;
    if !(width > 0.0 && height > 0.0) {
        return Err(BrowserError::AutomationFailed(
            "the addressed element has no visible bounding box".into(),
        ));
    }
    Ok(ObservedRect {
        url,
        x: num("x")?,
        y: num("y")?,
        width,
        height,
        page_x: num("pageX")?,
        page_y: num("pageY")?,
    })
}

/// Reads the overlay badge count returned by [`annotate_script`].
pub fn parse_annotate(raw: &str) -> Result<u32, BrowserError> {
    let value = checked(value_of(raw)?)?;
    Ok(value
        .get("count")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0))
}

/// Reads a bounded layout check report (`op: "checkLayout"`).
pub fn parse_layout_check(raw: &str) -> Result<super::protocol::LayoutCheckReport, BrowserError> {
    parse_layout_check_with_url(raw).map(|(_, report)| report)
}

/// Reads a bounded layout check report along with the live document URL (`location.href`)
/// reported by the page script so the host can re-verify read grants before returning it.
pub fn parse_layout_check_with_url(
    raw: &str,
) -> Result<(Option<String>, super::protocol::LayoutCheckReport), BrowserError> {
    let value = checked(value_of(raw)?)?;
    let url = value
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let report = serde_json::from_value(value)
        .map_err(|error| BrowserError::AutomationFailed(format!("invalid layout check: {error}")))?;
    Ok((url, report))
}

/// Reads a postcondition check: whether the page matched it.
pub fn parse_check(raw: &str) -> Result<bool, BrowserError> {
    let value = checked(value_of(raw)?)?;
    Ok(value
        .get("matched")
        .and_then(Value::as_bool)
        .unwrap_or(false))
}

/// How `browser read` renders the distilled content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistillFormat {
    Text,
    Markdown,
}

/// Script for `browser read --format text|markdown`: observe.js distills the page's main
/// content (title, byline, headings, paragraphs, lists, links, code, tables; navigation, sidebars,
/// footers and share/comment/ad blocks dropped) on-device, at most `max_chars` characters. A page
/// with no article comes back as best-effort text with a `note`, never as an error. It runs in
/// the agent's isolated world on engine tabs and in its own clean realm on webview tabs, reads
/// only text and attributes, and never focuses, scrolls or changes the page.
pub fn read_script(isolated: bool, format: DistillFormat, max_chars: Option<u32>) -> String {
    script(json!({
        "op": "read",
        "mode": match format {
            DistillFormat::Text => "text",
            DistillFormat::Markdown => "markdown",
        },
        "isolated": isolated,
        "maxChars": max_chars.unwrap_or(DEFAULT_TEXT_CHARS).clamp(1, MAX_TEXT_CHARS),
    }))
}

/// Script for `browser read --format dom`: the serialized document, bounded by `max_chars`.
pub fn read_dom_script(max_chars: Option<u32>) -> String {
    let max = max_chars
        .unwrap_or(DEFAULT_TEXT_CHARS)
        .clamp(1, MAX_TEXT_CHARS);
    format!(
        r#"(() => {{
  try {{
    const MAX = {max};
    const content = document.documentElement ? document.documentElement.outerHTML : "";
    return JSON.stringify({{
      ok: true,
      url: location.href,
      title: document.title || "",
      content: content.slice(0, MAX),
      truncated: content.length > MAX,
    }});
  }} catch (error) {{
    return JSON.stringify({{ ok: false, message: String(error) }});
  }}
}})()"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_scripts_report_through_the_checked_envelope() {
        // A read result is only ever parsed after the envelope check: the scripts must emit
        // `ok: true` on success and `ok: false` on failure, never a bare payload a hostile
        // page could shape into a forged grant or error code.
        let markdown = read_script(true, DistillFormat::Markdown, Some(500));
        assert!(markdown.contains(r#""op":"read""#), "{markdown}");
        assert!(markdown.contains(r#""mode":"markdown""#), "{markdown}");
        assert!(markdown.contains(r#""maxChars":500"#), "{markdown}");
        assert!(markdown.contains(r#""isolated":true"#), "{markdown}");
        let text = read_script(false, DistillFormat::Text, None);
        assert!(text.contains(r#""mode":"text""#), "{text}");
        assert!(text.contains(r#""isolated":false"#), "{text}");
        assert!(
            text.contains(&format!(r#""maxChars":{DEFAULT_TEXT_CHARS}"#)),
            "{text}"
        );
        let dom = read_dom_script(None);
        assert!(dom.contains("ok: true"), "{dom}");
        assert!(dom.contains("ok: false"), "{dom}");
        assert!(
            dom.contains(&format!("const MAX = {DEFAULT_TEXT_CHARS};")),
            "{dom}"
        );
        // The bound is clamped to the same ceiling a text observe has.
        assert!(read_dom_script(Some(u32::MAX)).contains(&format!("const MAX = {MAX_TEXT_CHARS};")));
        assert!(read_script(true, DistillFormat::Markdown, Some(0)).contains(r#""maxChars":1"#));
        assert!(read_script(true, DistillFormat::Text, Some(u32::MAX))
            .contains(&format!(r#""maxChars":{MAX_TEXT_CHARS}"#)));
    }

    #[test]
    fn parse_read_result_accepts_the_envelope_and_refuses_a_page_error() {
        let ok = parse_read_result(
            r##"{"ok":true,"url":"https://a.test/","title":"A","content":"# A","truncated":false}"##,
        )
        .expect("a well-formed read result parses");
        assert_eq!(ok.url, "https://a.test/");
        assert_eq!(ok.content, "# A");
        // A result without the distiller fields (the DOM format) reads as not distilled.
        assert!(!ok.distilled);
        assert_eq!(ok.note, None);
        // The page-result form (a JSON string carrying the payload) unwraps once.
        let wrapped = parse_read_result(
            "\"{\\\"ok\\\":true,\\\"url\\\":\\\"https://a.test/\\\",\\\"title\\\":\\\"\\\",\\\"content\\\":\\\"x\\\"}\"",
        )
        .expect("a string-wrapped result unwraps");
        assert_eq!(wrapped.content, "x");
        let refused = parse_read_result(r#"{"ok":false,"message":"boom"}"#)
            .expect_err("a page error is not content");
        assert!(matches!(refused, BrowserError::AutomationFailed(_)));
        assert!(parse_read_result(r#"{"url":"https://a.test/"}"#).is_err());
    }

    #[test]
    fn a_distilled_article_and_a_best_effort_page_both_read_as_content() {
        // The shapes observe.js returns for the article and no-article fixtures
        // (ui/src/lib/browserAgentObserve.test.ts runs the distiller itself).
        let article = parse_read_result(
            r##"{"ok":true,"url":"https://a.test/post","title":"Post","byline":"By Ada","content":"# Post\n\nBy Ada","truncated":false,"distilled":true,"note":null}"##,
        )
        .expect("an article read parses");
        assert!(article.distilled);
        assert_eq!(article.byline.as_deref(), Some("By Ada"));
        assert_eq!(article.note, None);
        // No article is still content, carried with its note rather than refused.
        let best_effort = parse_read_result(
            r##"{"ok":true,"url":"https://a.test/app","title":"App","byline":null,"content":"# Dashboard","truncated":false,"distilled":false,"note":"no main article was found"}"##,
        )
        .expect("a best-effort read parses");
        assert!(!best_effort.distilled);
        assert_eq!(best_effort.content, "# Dashboard");
        assert_eq!(
            best_effort.note.as_deref(),
            Some("no main article was found")
        );
    }

    #[test]
    fn password_refusal_preserves_typed_code() {
        let error = parse_act(r#"{"ok":false,"code":"BROWSER_CREDENTIAL_BLOCKED"}"#).unwrap_err();
        let error = ferryx_foundation::ipc_error::IpcError::from(error);
        assert_eq!(error.code.to_string(), "BROWSER_CREDENTIAL_BLOCKED");
    }

    fn element(reference: &str, role: &str, name: &str, tag: &str) -> ObservedElement {
        ObservedElement {
            reference: reference.into(),
            role: role.into(),
            name: name.into(),
            tag_name: tag.into(),
            disabled: false,
            checked: None,
        }
    }

    #[test]
    fn scripts_carry_the_op_and_never_the_page_text() {
        let observe = observe_script(false);
        assert!(observe.starts_with('(') && observe.ends_with(')'));
        assert!(observe.contains(r#""op":"observe""#));
        assert!(observe.contains(r#""max":1000"#));
        let fill = act_script(
            &BrowserAutomationAction::Fill {
                reference: "d1.4".into(),
                value: "x\"); alert(1); //".into(),
            },
            "input\ntextbox\n",
            true,
        )
        .expect("element action");
        assert!(fill.contains(r#""ref":"d1.4""#));
        assert!(fill.contains(r#""value":"x\"); alert(1); //""#));
        assert!(fill.contains(r#""isolated":true"#));
        assert!(act_script(
            &BrowserAutomationAction::Keypress {
                key: "Enter".into()
            },
            "",
            false
        )
        .is_none());
        assert_eq!(
            action_reference(&BrowserAutomationAction::Type {
                reference: Some("d1.2".into()),
                text: "a".into()
            }),
            Some("d1.2")
        );
        assert_eq!(
            action_reference(&BrowserAutomationAction::Scroll {
                reference: None,
                x: None,
                y: Some(9)
            }),
            None
        );
    }

    #[test]
    fn observations_parse_from_both_engines_result_shapes() {
        let page = r#"{"ok":true,"url":"https://a.test/","title":"A","doc":"d1","elements":[{"reference":"d1.1","role":"button","name":"Save","tagName":"button","disabled":false,"checked":null}],"frames":[{"kind":"iframe","title":"Other","src":"https://b.test/frame"}],"truncated":true}"#;
        let direct = parse_observation(page).expect("object result");
        let wrapped =
            parse_observation(&serde_json::to_string(page).unwrap()).expect("string result");
        assert_eq!(direct, wrapped);
        assert!(direct.truncated);
        assert_eq!(direct.frames[0].src, "https://b.test/frame");
        assert!(!direct.frames[0].entered);
        assert_eq!(direct.elements[0].fingerprint(), "button\nbutton\nSave");
    }

    #[test]
    fn text_mode_scripts_carry_a_bounded_budget_and_parse_the_text() {
        let text = observe_text_script(true, None);
        assert!(text.contains(r#""mode":"text""#) && text.contains(r#""maxChars":20000"#));
        assert!(observe_text_script(false, Some(u32::MAX)).contains(r#""maxChars":200000"#));
        assert!(observe_text_script(false, Some(0)).contains(r#""maxChars":1"#));
        assert!(
            observe_script(false).contains(r#""mode":null"#),
            "an element observe names no mode"
        );
        let page = r##"{"ok":true,"url":"https://a.test/","title":"A","doc":"d1","elements":[{"reference":"d1.1","role":"button","name":"Save","tagName":"button"}],"frames":[],"truncated":false,"text":"# Docs\n[d1.1] button \"Save\""}"##;
        let observed = parse_observation(page).expect("text observe");
        assert_eq!(observed.text, "# Docs\n[d1.1] button \"Save\"");
        assert_eq!(observed.elements[0].reference, "d1.1");
    }

    #[test]
    fn a_replaced_or_foreign_ref_is_stale_and_an_unknown_one_not_found() {
        let stale = r#"{"ok":false,"code":"stale","message":"the element was removed or replaced; observe again"}"#;
        assert_eq!(parse_act(stale), Err(BrowserError::AutomationSnapshotStale));
        let changed = r#"{"ok":false,"code":"changed","message":"x"}"#;
        assert_eq!(
            parse_act(changed),
            Err(BrowserError::AutomationSnapshotStale)
        );
        let unknown = r#"{"ok":false,"code":"unknown","message":"no element has this ref"}"#;
        assert!(matches!(
            parse_act(unknown),
            Err(BrowserError::AutomationTargetNotFound(_))
        ));
        let refused =
            r#"{"ok":false,"code":"noOption","message":"no option has this value or text"}"#;
        assert!(matches!(
            parse_act(refused),
            Err(BrowserError::AutomationFailed(_))
        ));
        assert_eq!(parse_act(r#"{"ok":true}"#), Ok(()));
        assert!(parse_act("undefined").is_err());
    }

    #[test]
    fn frame_refs_split_on_a_frame_key_only_and_page_reasons_read_leniently() {
        assert_eq!(split_frame_ref("f3:abc.5"), (Some("f3"), "abc.5"));
        assert_eq!(split_frame_ref("abc.5"), (None, "abc.5"));
        // Not a frame key: the whole text is the ref (the page fails it as unknown or stale).
        for raw in ["f:abc.1", "f0:abc.1", "x3:abc.1", "f3x:abc.1", "f03:abc.1"] {
            assert_eq!(split_frame_ref(raw), (None, raw));
        }
        assert_eq!(frame_ref("f12", "d.4"), "f12:d.4");
        let page = r#"{"ok":true,"url":"u","title":"t","doc":"d","elements":[],"frames":[
            {"kind":"iframe","title":"","src":"https://x.test/","entered":false,"reason":"frame_unsupported"},
            {"kind":"iframe","title":"","src":"","entered":false,"reason":"made-up"},
            {"kind":"iframe","title":"","src":"","entered":true}]}"#;
        let frames: Vec<BrowserAutomationFrame> = parse_observation(page)
            .unwrap()
            .frames
            .into_iter()
            .map(PageFrame::into_frame)
            .collect();
        use super::super::limits::AutomationLimit;
        assert_eq!(frames[0].reason, Some(AutomationLimit::FrameUnsupported));
        assert_eq!(frames[1].reason, Some(AutomationLimit::FrameUnsupported));
        assert_eq!(frames[2].reason, None);
        assert!(frames[2].entered);
    }

    #[test]
    fn a_text_box_is_matched_without_its_name() {
        assert_eq!(
            element("d.1", "textbox", "typed text", "div").fingerprint(),
            "div\ntextbox\n"
        );
        assert_eq!(
            element("d.2", "link", "Docs", "a").fingerprint(),
            "a\nlink\nDocs"
        );
    }

    #[test]
    fn points_and_checks_read_their_values() {
        assert_eq!(
            parse_point(r#"{"ok":true,"point":{"x":4.5,"y":8}}"#),
            Ok(Some((4.5, 8.0)))
        );
        assert_eq!(parse_point(r#"{"ok":true,"point":null}"#), Ok(None));
        assert_eq!(parse_check(r#"{"ok":true,"matched":true}"#), Ok(true));
        assert_eq!(parse_check(r#"{"ok":true,"matched":false}"#), Ok(false));
    }

    #[test]
    fn postconditions_take_page_state_only() {
        let (text, timeout) = postcondition_script(
            &BrowserWaitCondition::WithTimeout {
                inner: Box::new(BrowserWaitCondition::Text {
                    text: "Saved".into(),
                }),
                timeout_ms: 2000,
            },
            false,
        )
        .expect("text");
        assert!(text.contains(r#""kind":"text","value":"Saved""#));
        assert_eq!(timeout, Some(2000));
        let (load, _) = postcondition_script(
            &BrowserWaitCondition::LoadState {
                state: "DOMContentLoaded".into(),
            },
            true,
        )
        .unwrap();
        assert!(load.contains(r#""value":"interactive""#));
        assert!(postcondition_script(
            &BrowserWaitCondition::Function {
                script: "true".into()
            },
            false
        )
        .is_err());
        assert!(postcondition_script(
            &BrowserWaitCondition::LoadState {
                state: "networkidle".into()
            },
            false
        )
        .is_err());
    }

    #[test]
    fn scoped_observe_rect_annotate_layout_and_secret_scripts_parse_cleanly() {
        let scoped = observe_script_with_options(
            true,
            &ObserveOptions {
                selector: Some("#main".into()),
                reference: None,
                expect: None,
                show_hidden: true,
            },
        );
        assert!(scoped.contains(r##""selector":"#main""##));
        assert!(scoped.contains(r#""showHidden":true"#));

        let rect = rect_script("d1.2", Some("button\nbutton\nSave"), true);
        assert!(rect.contains(r#""op":"rect""#));
        let parsed_rect = parse_rect(
            r#"{"ok":true,"url":"https://a.test/","rect":{"x":10,"y":20,"width":100,"height":40,"pageX":10,"pageY":220}}"#,
        )
        .expect("rect parses");
        assert_eq!(parsed_rect.page_y, 220.0);
        assert_eq!(parsed_rect.width, 100.0);

        assert!(annotate_script(true, true).contains(r#""op":"annotate""#));
        assert!(clear_annotations_script(true).contains(r#""op":"clearAnnotations""#));
        assert_eq!(parse_annotate(r#"{"ok":true,"count":7}"#), Ok(7));

        assert!(check_layout_script(true).contains(r#""op":"checkLayout""#));
        let report = parse_layout_check(
            r#"{"ok":true,"overflowX":true,"overflowingContainers":[{"selector":"div.card","scrollWidth":500,"clientWidth":320,"overflowPx":180}],"emptySvgs":[{"selector":"svg.icon","width":0,"height":0}],"truncated":false}"#,
        )
        .expect("layout report parses");
        assert!(report.overflow_x);
        assert_eq!(report.overflowing_containers.len(), 1);
        assert_eq!(report.empty_svgs.len(), 1);

        let (live_url, report_with_url) = parse_layout_check_with_url(
            r#"{"ok":true,"url":"https://a.test/page","overflowX":false,"overflowingContainers":[],"emptySvgs":[],"truncated":false}"#,
        )
        .expect("layout report with url parses");
        assert_eq!(live_url.as_deref(), Some("https://a.test/page"));
        assert!(!report_with_url.overflow_x);
        assert!(OBSERVE_SOURCE.contains("'__ferryx_agent_overlay'"));
        assert!(!OBSERVE_SOURCE.contains("op.key + '__overlay'"));

        let sf = secret_fill_script("d1.1", "input\ntextbox\n", "hunter2");
        assert!(sf.contains(r#""type":"secretFill""#));
        assert!(sf.contains(r#""isolated":true"#));
    }
}
