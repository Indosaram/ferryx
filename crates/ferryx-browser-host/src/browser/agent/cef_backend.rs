//! Observe/act for Chromium (CEF) engine tabs, driven over the engine's in-process DevTools
//! message API. The engine opens no DevTools port: every call travels the engine's stdin/stdout
//! line protocol (`Command::Devtools` / `Event::Devtools`), so nothing else on the machine can
//! reach it. System webview tabs keep their own path in `ipc::browser`.
//!
//! Clicks and keys are trusted input (`Input.dispatch*Event`), unlike the synthetic DOM events
//! the webview path has to use.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::Duration;

use parking_lot::Mutex;

use ferryx_browser_engine_protocol::ELEMENT_PICK_BINDING;
use serde_json::{json, Value};

use super::runtime::recheck_act;
use super::{cdp, observe};
use crate::browser::cef_engine;
use crate::browser::model::BrowserAutomationAction;
use crate::browser::snapshot_source::{
    BrowserSnapshot, BrowserSnapshotSource, SnapshotFormat, SnapshotOptions,
};
use crate::browser::BrowserError;
use ferryx_foundation::ipc_error::IpcError;

/// One DevTools call; matches the webview evaluation timeout.
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// A screenshot of a large page can take longer than a script.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);
/// Rendering a multi-page PDF can take longer than a screenshot.
const PDF_TIMEOUT: Duration = Duration::from_secs(30);

async fn call(browser_id: &str, method: &str, params: Value) -> Result<Value, BrowserError> {
    cef_engine::devtools(browser_id, method, params, CALL_TIMEOUT).await
}

/// Evaluates a page script and returns its value as JSON text (`undefined` for none), the
/// same shape the system webview's evaluation callback reports.
pub async fn eval(browser_id: &str, script: &str) -> Result<String, BrowserError> {
    let result = call(browser_id, "Runtime.evaluate", cdp::evaluate_params(script)).await?;
    cdp::evaluate_result(&result)
}

/// Agent scripts run in an isolated world of the tab's main frame: its globals and DOM
/// wrappers are invisible to the page's scripts, so the ref store and the observer's helpers
/// cannot be read or replaced by the page. CDP creates a new world per call, so its context
/// is kept per tab until a navigation destroys it.
static WORLDS: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Default::default);
const WORLD_NAME: &str = "ferryx-agent";

/// Last `Emulation.setDefaultBackgroundColorOverride` RGB applied per tab, so direct JPEG
/// screenshots composite transparent pages inside Chromium's compositor without re-sending
/// the override on every frame.
static BG_OVERRIDE: LazyLock<Mutex<HashMap<String, [u8; 3]>>> = LazyLock::new(Default::default);

async fn isolated_context(browser_id: &str) -> Result<i64, BrowserError> {
    if let Some(context) = WORLDS.lock().get(browser_id).copied() {
        return Ok(context);
    }
    let tree = call(browser_id, "Page.getFrameTree", json!({})).await?;
    let frame = tree
        .pointer("/frameTree/frame/id")
        .and_then(Value::as_str)
        .ok_or_else(|| BrowserError::AutomationFailed("the page has no main frame".into()))?
        .to_string();
    let world = call(
        browser_id,
        "Page.createIsolatedWorld",
        json!({ "frameId": frame, "worldName": WORLD_NAME }),
    )
    .await?;
    let context = world
        .get("executionContextId")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            BrowserError::AutomationFailed("Page.createIsolatedWorld returned no context".into())
        })?;
    WORLDS.lock().insert(browser_id.to_string(), context);
    Ok(context)
}

/// Evaluates an agent script in the tab's isolated world. A context the last navigation
/// destroyed is replaced once; any other failure is returned, never retried (an act must not
/// run twice).
pub async fn eval_isolated(browser_id: &str, script: &str) -> Result<String, BrowserError> {
    let mut replaced = false;
    loop {
        let context = isolated_context(browser_id).await?;
        let mut params = cdp::evaluate_params(script);
        params["contextId"] = json!(context);
        match call(browser_id, "Runtime.evaluate", params).await {
            Ok(result) => return cdp::evaluate_result(&result),
            Err(BrowserError::AutomationFailed(message))
                if !replaced && cdp::is_lost_context(&message) =>
            {
                WORLDS.lock().remove(browser_id);
                replaced = true;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Gives the element picker's `pickReady` post a channel in the agent's isolated world: the
/// [`ELEMENT_PICK_BINDING`] Ferryx added to that world only, so page script can neither call it
/// nor forge a pick. Runs before [`crate::browser::bridge::picker_arm_script`], which posts
/// through `__ferryxWorld`.
fn pick_channel_script() -> String {
    format!(
        r#"(() => {{
  const bind = globalThis.{ELEMENT_PICK_BINDING};
  if (typeof bind !== 'function') throw new Error('the element pick binding is not installed in this world');
  const api = globalThis.__ferryxWorld || (globalThis.__ferryxWorld = {{}});
  api.post = (message) => {{
    if (!message || message.kind !== 'pickReady') return false;
    bind(String(message.token));
    return true;
  }};
}})();"#
    )
}

/// Arms Ferryx's element picker in the tab: the user's next click on the page picks an element,
/// and the engine reports it as a call of [`ELEMENT_PICK_BINDING`] carrying `token`. The picker
/// runs in the agent's isolated world, so the picked element gets a ref from the same store an
/// observe uses ([`read_element_pick`]).
pub async fn arm_element_pick(browser_id: &str, token: &str) -> Result<(), BrowserError> {
    call(
        browser_id,
        "Runtime.addBinding",
        json!({ "name": ELEMENT_PICK_BINDING, "executionContextName": WORLD_NAME }),
    )
    .await?;
    let script = format!(
        "{}\n{}",
        pick_channel_script(),
        crate::browser::bridge::picker_arm_script(token)
    );
    eval_isolated(browser_id, &script).await.map(|_| ())
}

/// Arms the rich Design-Mode element picker (`cdp::element_picker_arm_script`) in the tab's
/// isolated world with visual highlight overlay, selector/dimension badge, Escape-to-cancel,
/// and bounded HTML/computedStyles extraction.
pub async fn arm_design_element_pick(browser_id: &str, token: &str) -> Result<(), BrowserError> {
    call(
        browser_id,
        "Runtime.addBinding",
        json!({ "name": ELEMENT_PICK_BINDING, "executionContextName": WORLD_NAME }),
    )
    .await?;
    let script = format!(
        "{}\n{}",
        pick_channel_script(),
        cdp::element_picker_arm_script(Some(token))
    );
    eval_isolated(browser_id, &script).await.map(|_| ())
}

/// Removes the picker's listeners, highlight overlay, and badge, and drops its pick.
pub async fn disarm_element_pick(browser_id: &str) -> Result<(), BrowserError> {
    eval_isolated(browser_id, cdp::element_picker_cancel_script())
        .await
        .map(|_| ())
}

/// Reads the armed design-mode picker's structured [`cdp::PickedElementPayload`], attaches the
/// picked element's observe ref when available, disarms the overlay, and captures a cropped PNG
/// via CDP `Page.captureScreenshot` `clip`.
pub async fn finish_design_element_pick(
    browser_id: &str,
) -> Result<cdp::PickedElementPayload, BrowserError> {
    let raw = eval_isolated(browser_id, crate::browser::bridge::PICKER_READ_SCRIPT).await?;
    let element_ref = eval_isolated(browser_id, &observe::pick_ref_script())
        .await
        .ok()
        .and_then(|raw_ref| observe::parse_pick_ref(&raw_ref).ok());
    let _ = disarm_element_pick(browser_id).await;
    let mut payload = cdp::parse_picked_element_payload(&raw)?;
    payload.element_ref = element_ref;
    if payload.bounding_rect.width > 0.0 && payload.bounding_rect.height > 0.0 {
        if let Ok(snapshot) = capture_clipped(browser_id, &payload.bounding_rect).await {
            use base64::Engine as _;
            payload.screenshot_png_base64 =
                Some(base64::engine::general_purpose::STANDARD.encode(&snapshot.bytes));
        }
    }
    Ok(payload)
}

/// Directly inspects the DOM element at viewport coordinates `(x, y)` in the isolated world and
/// attaches a cropped PNG screenshot captured via CDP `Page.captureScreenshot` `clip`.
pub async fn pick_element_at_point(
    browser_id: &str,
    x: f64,
    y: f64,
) -> Result<cdp::PickedElementPayload, BrowserError> {
    let script = cdp::element_at_point_script(x, y)?;
    let raw = eval_isolated(browser_id, &script).await?;
    let mut payload = cdp::parse_picked_element_payload(&raw)?;
    if payload.bounding_rect.width > 0.0 && payload.bounding_rect.height > 0.0 {
        let snapshot = capture_clipped(browser_id, &payload.bounding_rect).await?;
        use base64::Engine as _;
        payload.screenshot_png_base64 =
            Some(base64::engine::general_purpose::STANDARD.encode(&snapshot.bytes));
    }
    Ok(payload)
}

/// The armed picker's pick (the JSON `PICKER_READ_SCRIPT` reads) and the picked element's ref.
pub async fn read_element_pick(browser_id: &str) -> Result<(String, String), BrowserError> {
    let pick = eval_isolated(browser_id, crate::browser::bridge::PICKER_READ_SCRIPT).await?;
    let reference =
        observe::parse_pick_ref(&eval_isolated(browser_id, &observe::pick_ref_script()).await?)?;
    Ok((pick, reference))
}

/// The token of a pick call: the payload of the engine's forwarded `Runtime.bindingCalled` for
/// [`ELEMENT_PICK_BINDING`], or `None` for any other binding.
pub fn picked_token(params: &Value) -> Option<&str> {
    (params.get("name")?.as_str()? == ELEMENT_PICK_BINDING)
        .then(|| params.get("payload")?.as_str())
        .flatten()
}

/// A CDP event the tab's engine forwarded (child sessions, network log, drag data).
pub fn on_devtools_event(browser_id: &str, session: Option<&str>, method: &str, params: &Value) {
    super::cdp_automation::on_devtools_event(browser_id, session, method, params);
}

/// Drops the tab's cached world and capture records (tab closed).
pub fn forget(browser_id: &str) {
    super::cdp_automation::forget(browser_id);
    WORLDS.lock().remove(browser_id);
    BG_OVERRIDE.lock().remove(browser_id);
    ARMED.lock().retain(|(tab, _)| tab != browser_id);
    ARM_BACKOFF.lock().remove(browser_id);
    POLICY_SCRIPTS.lock().remove(browser_id);
}

/// The cookies Chromium would send to `urls`, HttpOnly ones included (`document.cookie` cannot
/// see those). No urls means the current page and its frames.
pub async fn cookies(
    browser_id: &str,
    urls: &[String],
) -> Result<Vec<cookie::Cookie<'static>>, BrowserError> {
    let params = if urls.is_empty() {
        json!({})
    } else {
        json!({ "urls": urls })
    };
    let result = call(browser_id, "Network.getCookies", params).await?;
    crate::browser::sign_in_handoff::cdp_cookies(&result)
        .into_iter()
        .map(crate::browser::cookie_from_imported)
        .collect()
}

/// `Network.setCookie` params for one cookie; `url` scopes a cookie that names no domain.
fn set_cookie_params(cookie: &crate::browser::PersistedCookie, url: &str) -> Value {
    let mut params = json!({
        "name": cookie.name,
        "value": cookie.value,
        "path": cookie.path.as_deref().filter(|path| path.starts_with('/')).unwrap_or("/"),
        "secure": cookie.secure,
        "httpOnly": cookie.http_only,
    });
    match cookie
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
    {
        Some(domain) => params["domain"] = json!(domain),
        None => params["url"] = json!(url),
    }
    if let Some(expires) = cookie.expires_unix {
        params["expires"] = json!(expires);
    }
    let same_site = match cookie.same_site.as_deref() {
        Some("strict") => Some("Strict"),
        Some("lax") => Some("Lax"),
        Some("none") => Some("None"),
        _ => None,
    };
    if let Some(same_site) = same_site {
        params["sameSite"] = json!(same_site);
    }
    params
}

/// Sets one cookie in the tab's profile, HttpOnly and SameSite kept.
pub async fn set_cookie(
    browser_id: &str,
    cookie: &crate::browser::PersistedCookie,
    url: &str,
) -> Result<(), BrowserError> {
    let result = call(
        browser_id,
        "Network.setCookie",
        set_cookie_params(cookie, url),
    )
    .await?;
    // Older CDP answers `success: false` instead of an error for a cookie it refused.
    if result.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(BrowserError::AutomationFailed(format!(
            "Chromium refused cookie '{}'",
            cookie.name
        )));
    }
    Ok(())
}

/// Maximum cookies sent in one `Network.setCookies` CDP batch call.
const SET_COOKIES_BATCH_SIZE: usize = 256;

/// Sets many cookies in the tab's profile via batched `Network.setCookies` calls (chunks of
/// [`SET_COOKIES_BATCH_SIZE`]), falling back to individual `Network.setCookie` calls for a chunk
/// if the batch call fails so valid cookies still restore and malformed ones keep exact errors.
pub async fn set_cookies(
    browser_id: &str,
    cookies: &[crate::browser::PersistedCookie],
    url: &str,
) -> Result<(), BrowserError> {
    if cookies.is_empty() {
        return Ok(());
    }
    for chunk in cookies.chunks(SET_COOKIES_BATCH_SIZE) {
        let params: Vec<Value> = chunk
            .iter()
            .map(|cookie| set_cookie_params(cookie, url))
            .collect();
        if call(
            browser_id,
            "Network.setCookies",
            json!({ "cookies": params }),
        )
        .await
        .is_err()
        {
            for cookie in chunk {
                set_cookie(browser_id, cookie, url).await?;
            }
        }
    }
    Ok(())
}

/// Deletes the cookie `name` that `url` would receive (narrowed by domain and path when given).
pub async fn delete_cookie(
    browser_id: &str,
    name: &str,
    url: &str,
    domain: Option<&str>,
    path: Option<&str>,
) -> Result<(), BrowserError> {
    let mut params = json!({ "name": name, "url": url });
    if let Some(domain) = domain {
        params["domain"] = json!(domain);
    }
    if let Some(path) = path {
        params["path"] = json!(path);
    }
    call(browser_id, "Network.deleteCookies", params)
        .await
        .map(|_| ())
}

/// Records the page's console into `window.__FERRYX_BROWSER_CONSOLE__`, the ring the system
/// webview's guest bridge keeps, so the same drain script reads both engines. It wraps the
/// console only: Chromium keeps showing page dialogs itself.
///
/// Arguments are serialized with bounded depth/width/length (`MAX_ENTRY_CHARS = 4096`) and the
/// ring enforces a `MAX_RING_CHARS = 2 MiB` memory cap so noisy SPAs logging huge objects cannot
/// stall the page or exceed `MAX_RESPONSE_BYTES` when drained.
const CONSOLE_CAPTURE_SCRIPT: &str = r#"(() => {
  if (window.__ferryxConsoleCapture) return;
  Object.defineProperty(window, '__ferryxConsoleCapture', { value: true });
  const MAX_ENTRIES = 500;
  const MAX_ENTRY_CHARS = 4096;
  const MAX_RING_CHARS = 2 * 1024 * 1024;
  const MAX_DEPTH = 4;
  const MAX_PROPS = 30;
  const MAX_ARRAY_ITEMS = 20;
  const TRUNC = '...[truncated]';
  const ring = (window.__FERRYX_BROWSER_CONSOLE__ = window.__FERRYX_BROWSER_CONSOLE__ || []);
  let ringChars = 0;
  for (let i = 0; i < ring.length; i++) {
    ringChars += ring[i] && ring[i].text ? String(ring[i].text).length : 0;
  }
  const clip = (s) => (s.length > MAX_ENTRY_CHARS ? s.slice(0, MAX_ENTRY_CHARS) + TRUNC : s);
  const push = (level, text) => {
    const safeText = clip(String(text));
    while (ring.length > 0 && (ring.length >= MAX_ENTRIES || ringChars + safeText.length > MAX_RING_CHARS)) {
      const removed = ring.shift();
      ringChars -= removed && removed.text ? String(removed.text).length : 0;
      if (ringChars < 0) ringChars = 0;
    }
    ring.push({ level: String(level), text: safeText, atMs: Date.now() });
    ringChars += safeText.length;
  };
  const showBounded = (val, depth, seen) => {
    if (val === null) return 'null';
    if (val === undefined) return 'undefined';
    const t = typeof val;
    if (t === 'string') return depth === 0 ? clip(val) : JSON.stringify(clip(val));
    if (t !== 'object') return String(val);
    if (seen.has(val)) return '"[Circular]"';
    if (depth >= MAX_DEPTH) return Array.isArray(val) ? `"[Array(${val.length})]"` : '"[Object]"';
    seen.add(val);
    try {
      if (Array.isArray(val)) {
        const len = Math.min(val.length, MAX_ARRAY_ITEMS);
        const parts = [];
        let approx = 2;
        for (let i = 0; i < len; i++) {
          const item = showBounded(val[i], depth + 1, seen);
          parts.push(item);
          approx += item.length + 1;
          if (approx > MAX_ENTRY_CHARS) return '[' + parts.join(',') + ',' + TRUNC + ']';
        }
        if (val.length > MAX_ARRAY_ITEMS) parts.push(`"...+${val.length - MAX_ARRAY_ITEMS} more"`);
        return '[' + parts.join(',') + ']';
      }
      const keys = Object.keys(val);
      const len = Math.min(keys.length, MAX_PROPS);
      const parts = [];
      let approx = 2;
      for (let i = 0; i < len; i++) {
        const k = keys[i];
        let v;
        try { v = showBounded(val[k], depth + 1, seen); } catch (_) { v = '"[Throws]"'; }
        const pair = JSON.stringify(k) + ':' + v;
        parts.push(pair);
        approx += pair.length + 1;
        if (approx > MAX_ENTRY_CHARS) return '{' + parts.join(',') + ',' + TRUNC + '}';
      }
      if (keys.length > MAX_PROPS) parts.push(`"...":"+${keys.length - MAX_PROPS} more"`);
      return '{' + parts.join(',') + '}';
    } finally {
      seen.delete(val);
    }
  };
  const show = (arg) => {
    try { return showBounded(arg, 0, new WeakSet()); } catch (_) { return clip(String(arg)); }
  };
  ['log', 'info', 'warn', 'error'].forEach((level) => {
    const original = console[level];
    if (typeof original !== 'function') return;
    console[level] = function (...args) {
      try {
        let out = '';
        for (let i = 0; i < args.length; i++) {
          if (i > 0) out += ' ';
          out += show(args[i]);
          if (out.length > MAX_ENTRY_CHARS) { out = out.slice(0, MAX_ENTRY_CHARS) + TRUNC; break; }
        }
        push(level, out);
      } catch (_) {}
      return original.apply(this, args);
    };
  });
  window.addEventListener('error', (event) => {
    try {
      push('error', event.error && event.error.stack ? String(event.error.stack) : `${event.message} at ${event.filename}:${event.lineno}:${event.colno}`);
    } catch (_) {}
  });
})()"#;

/// Records page dialogs the way the system webview's guest bridge does, logging them in
/// `window.__FERRYX_BROWSER_DIALOGS__` so the shared drain, policy and handle scripts work on
/// both engines. Under the default `passthrough` policy the page's own `alert`/`confirm`/`prompt`
/// still runs and the person answers it (`handled: false`, `action: 'native'`, `result` = what
/// they chose), so arming changes nothing a human sees. Once an agent sets a policy or arms a
/// next action, `window.__FERRYX_DIALOG_STATE__` answers the dialog instead.
const DIALOG_CAPTURE_SCRIPT: &str = r#"(() => {
  if (window.__ferryxDialogCapture) return;
  Object.defineProperty(window, '__ferryxDialogCapture', { value: true });
  const history = (window.__FERRYX_BROWSER_DIALOGS__ = window.__FERRYX_BROWSER_DIALOGS__ || []);
  const state = (window.__FERRYX_DIALOG_STATE__ = window.__FERRYX_DIALOG_STATE__ || { policy: 'passthrough', pending: null, nextAction: null });
  const native = {
    alert: typeof window.alert === 'function' ? window.alert.bind(window) : null,
    confirm: typeof window.confirm === 'function' ? window.confirm.bind(window) : null,
    prompt: typeof window.prompt === 'function' ? window.prompt.bind(window) : null,
  };
  const push = (entry) => {
    history.push(entry);
    if (history.length > 100) history.shift();
  };
  const record = (type, message, defaultValue) => {
    const next = state.nextAction;
    if (!(next && next.action) && state.policy === 'passthrough') {
      const atMs = Date.now();
      const original = native[type];
      const answer = original ? (type === 'prompt' ? original(message, defaultValue) : original(message)) : undefined;
      push({
        id: atMs.toString(36) + Math.random().toString(36).slice(2, 6),
        type, message: String(message),
        defaultValue: defaultValue !== undefined && defaultValue !== null ? String(defaultValue) : null,
        atMs, handled: false, action: 'native',
        result: answer === undefined || answer === null ? null : String(answer),
      });
      if (type === 'confirm') return answer === true;
      if (type === 'prompt') return answer === undefined ? null : answer;
      return undefined;
    }
    state.nextAction = null;
    const accept = next && next.action ? next.action === 'accept' : state.policy === 'auto-accept';
    let result;
    if (type === 'confirm') result = accept ? 'true' : 'false';
    else if (type === 'prompt') {
      const typed = next && next.promptText !== undefined && next.promptText !== null ? next.promptText : defaultValue;
      result = accept ? String(typed === undefined || typed === null ? '' : typed) : null;
    } else result = accept ? 'ok' : 'dismissed';
    const entry = {
      id: Date.now().toString(36) + Math.random().toString(36).slice(2, 6),
      type, message: String(message),
      defaultValue: defaultValue !== undefined && defaultValue !== null ? String(defaultValue) : null,
      atMs: Date.now(), handled: true, action: accept ? 'accept' : 'dismiss', result,
    };
    state.pending = entry;
    push(entry);
    if (type === 'confirm') return result === 'true';
    if (type === 'prompt') return result;
    return undefined;
  };
  window.alert = function (message) { record('alert', message); };
  window.confirm = function (message) { return record('confirm', message); };
  window.prompt = function (message, defaultValue) { return record('prompt', message, defaultValue); };
})()"#;

/// Which capture scripts each tab already runs at document start.
static ARMED: LazyLock<Mutex<std::collections::HashSet<(String, &'static str)>>> =
    LazyLock::new(Default::default);

/// Runs a capture script in the tab's current document now and in every later one at
/// document start (page world, before page scripts). Installed once per tab.
async fn arm(browser_id: &str, script: &'static str) -> Result<(), BrowserError> {
    let key = (browser_id.to_string(), script);
    if ARMED.lock().contains(&key) {
        return Ok(());
    }
    call(
        browser_id,
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": script }),
    )
    .await?;
    eval(browser_id, script).await?;
    ARMED.lock().insert(key);
    Ok(())
}

/// Starts console capture in the tab. Output logged before the first call is not recorded.
pub async fn arm_console(browser_id: &str) -> Result<(), BrowserError> {
    arm(browser_id, CONSOLE_CAPTURE_SCRIPT).await
}

/// Starts dialog capture in the tab. Dialogs are recorded from then on; the person still answers
/// them until an agent sets a policy.
pub async fn arm_dialogs(browser_id: &str) -> Result<(), BrowserError> {
    arm(browser_id, DIALOG_CAPTURE_SCRIPT).await?;
    ARM_BACKOFF.lock().remove(browser_id);
    Ok(())
}

/// The new-document script identifier of each tab's dialog policy, so a later policy replaces it.
static POLICY_SCRIPTS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Sets the tab's dialog policy in the current document and in every later one: capture is
/// armed, the previous policy's new-document script is removed and this policy's is added
/// (Chromium runs scripts at document start in the order they were added, after the capture).
pub async fn set_dialog_policy(browser_id: &str, policy: &str) -> Result<(), BrowserError> {
    arm_dialogs(browser_id).await?;
    let script = crate::browser::guest::build_dialog_policy_script(policy);
    let previous = POLICY_SCRIPTS.lock().remove(browser_id);
    if let Some(identifier) = previous {
        // A stale identifier (the engine restarted, or the script already went with its target)
        // must not stop the new policy from being installed.
        if let Err(error) = call(
            browser_id,
            "Page.removeScriptToEvaluateOnNewDocument",
            json!({ "identifier": identifier }),
        )
        .await
        {
            tracing::debug!(%browser_id, %error, "the previous dialog policy script was not removed");
        }
    }
    let added = call(
        browser_id,
        "Page.addScriptToEvaluateOnNewDocument",
        json!({ "source": script }),
    )
    .await?;
    if let Some(identifier) = added.get("identifier").and_then(Value::as_str) {
        POLICY_SCRIPTS
            .lock()
            .insert(browser_id.to_string(), identifier.to_string());
    }
    eval(browser_id, &script).await?;
    Ok(())
}

/// How long a tab whose agent-triggered arm failed is left alone before the next try. A failing
/// arm can wait out [`CALL_TIMEOUT`], and it must not add that wait to every agent command.
const ARM_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// When each tab's last agent-triggered dialog arm failed.
static ARM_BACKOFF: LazyLock<Mutex<HashMap<String, std::time::Instant>>> =
    LazyLock::new(Default::default);

/// [`arm_dialogs`] for the implicit arm that precedes an agent command. After a failure the tab
/// is skipped for [`ARM_RETRY_BACKOFF`] (`Ok`, nothing sent), so the commands in that window run
/// at once. A policy or respond call arms through [`arm_dialogs`] and ignores the backoff.
pub async fn arm_dialogs_for_agent(browser_id: &str) -> Result<(), BrowserError> {
    arm_dialogs_for_agent_at(browser_id, std::time::Instant::now()).await
}

async fn arm_dialogs_for_agent_at(
    browser_id: &str,
    now: std::time::Instant,
) -> Result<(), BrowserError> {
    let failed_at = ARM_BACKOFF.lock().get(browser_id).copied();
    if failed_at.is_some_and(|at| now.saturating_duration_since(at) < ARM_RETRY_BACKOFF) {
        return Ok(());
    }
    let armed = arm_dialogs(browser_id).await;
    if armed.is_err() {
        ARM_BACKOFF.lock().insert(browser_id.to_string(), now);
    }
    armed
}

/// Whether the tab is on screen for an act. The approval card hides the engine tabs while it is
/// up, and a requester hears the answer before the closing card has shown them again: within
/// [`service::APPROVAL_RESHOW_GRACE`] of an answer, an act on a hidden tab waits for it to come
/// back (F3 r2, todo 69: the screenshot right after Approve answered `tab_hidden` on a tab the
/// user saw). Otherwise a hidden tab is hidden at once.
///
/// [`service::APPROVAL_RESHOW_GRACE`]: super::runtime::APPROVAL_RESHOW_GRACE
async fn on_screen(browser_id: &str) -> bool {
    if !cef_engine::is_hidden(browser_id) {
        return true;
    }
    match super::runtime::approval_reshow_left(std::time::Instant::now()) {
        Some(left) => cef_engine::wait_shown(browser_id, left).await,
        None => false,
    }
}

/// Whether the tab is hidden, checked before a trusted click or key: on a hidden tab whose
/// current document never painted (loaded or navigated while hidden) Chromium drops the input
/// while answering every `Input.dispatch*` call, so that act is the typed `tab_hidden` refusal
/// before any input is sent (Windows GUI QA r5, todo 35; the WebView2 dispatch applies the
/// same [`cdp::paint_gate`]). A painted hidden tab and a visible tab take the input; a visible
/// tab is not probed. A probe call that fails returns its own error, and no input is sent.
pub(super) async fn trusted_input_gate(browser_id: &str) -> Result<bool, BrowserError> {
    let hidden = !on_screen(browser_id).await;
    if hidden {
        let answer = call(browser_id, "Runtime.evaluate", cdp::paint_probe_params()).await?;
        cdp::paint_gate(cdp::painted(&answer))?;
    }
    Ok(hidden)
}

/// Runs an element action addressed by ref. Clicks are trusted mouse input at the element's
/// center when nothing covers it; typing focuses the element and inserts the text as trusted
/// input; everything else (and a covered click) runs the page-side action.
///
/// Every page script and input event is preceded by [`recheck_act`], so an act whose
/// controller lost its session or tab lease midway dispatches nothing further.
pub async fn act_element(
    browser_id: &str,
    action: &BrowserAutomationAction,
    expect: &str,
) -> Result<(), BrowserError> {
    // A ref of a cross-origin frame the host entered runs in that frame's own world.
    if let Some((Some(key), inner)) =
        observe::action_reference(action).map(observe::split_frame_ref)
    {
        return super::cdp_automation::act_in_frame(browser_id, key, inner, action, expect).await;
    }
    let clicks = match action {
        BrowserAutomationAction::Click { .. } => Some(1),
        BrowserAutomationAction::Dblclick { .. } => Some(2),
        _ => None,
    };
    if let (Some(clicks), Some(reference)) = (clicks, observe::action_reference(action)) {
        recheck_act(browser_id)?;
        let raw =
            eval_isolated(browser_id, &observe::point_script(reference, expect, true)).await?;
        if let Some((x, y)) = observe::parse_point(&raw)? {
            recheck_act(browser_id)?;
            let hidden = trusted_input_gate(browser_id).await?;
            for event in cdp::click_events(x, y, clicks, hidden) {
                recheck_act(browser_id)?;
                call(browser_id, "Input.dispatchMouseEvent", event).await?;
            }
            return Ok(());
        }
    }
    if let BrowserAutomationAction::Type {
        reference: Some(reference),
        text,
    } = action
    {
        recheck_act(browser_id)?;
        observe::parse_act(
            &eval_isolated(
                browser_id,
                &observe::credential_check_script(reference, expect),
            )
            .await?,
        )?;
        // Focus the resolved element and verify the focus landed on it, so a focus handler
        // cannot redirect the trusted insertText below into a different element.
        let script = observe::focus_bind_script(reference, expect);
        recheck_act(browser_id)?;
        observe::parse_act(&eval_isolated(browser_id, &script).await?)?;
        recheck_act(browser_id)?;
        call(browser_id, "Input.insertText", json!({ "text": text })).await?;
        return Ok(());
    }
    let script = observe::act_script(action, expect, true)
        .ok_or_else(|| BrowserError::AutomationFailed("the action addresses no element".into()))?;
    recheck_act(browser_id)?;
    observe::parse_act(&eval_isolated(browser_id, &script).await?)
}

/// Performs the trusted-input form of an action that addresses no element (keypress, typing
/// into the focused element). Returns `false` when it has none, so the caller runs its script.
pub async fn act(browser_id: &str, action: &BrowserAutomationAction) -> Result<bool, BrowserError> {
    match action {
        BrowserAutomationAction::Keypress { key } => {
            let keypress = crate::browser_input::parse_keypress(key)?;
            recheck_act(browser_id)?;
            trusted_input_gate(browser_id).await?;
            for event in cdp::key_events(&keypress) {
                recheck_act(browser_id)?;
                call(browser_id, "Input.dispatchKeyEvent", event).await?;
            }
            Ok(true)
        }
        BrowserAutomationAction::Type {
            reference: None,
            text,
        } => {
            // Typing at the current focus is only safe for a non-credential field; the check
            // below refuses a password field, and it runs before anything is inserted.
            recheck_act(browser_id)?;
            observe::parse_act(
                &eval_isolated(browser_id, observe::focused_credential_check_script()).await?,
            )?;
            recheck_act(browser_id)?;
            call(browser_id, "Input.insertText", json!({ "text": text })).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Dispatches a trusted CDP mouse click at viewport coordinates `(x, y)` (CSS pixels).
pub async fn click_point(
    browser_id: &str,
    x: f64,
    y: f64,
    click_count: u32,
) -> Result<(), BrowserError> {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return Err(BrowserError::AutomationFailed(
            "click coordinates must be finite and non-negative".into(),
        ));
    }
    let count = click_count.clamp(1, 3);
    recheck_act(browser_id)?;
    let hidden = trusted_input_gate(browser_id).await?;
    for event in cdp::click_events(x, y, count, hidden) {
        recheck_act(browser_id)?;
        call(browser_id, "Input.dispatchMouseEvent", event).await?;
    }
    Ok(())
}

/// Options for enhanced CDP PNG screenshots (`full_page`, element `reference`, `annotated`).
#[derive(Debug, Clone, Default)]
pub struct CaptureOptions {
    pub full_page: bool,
    pub reference: Option<String>,
    pub expect: Option<String>,
    pub expected_origin: Option<String>,
    pub annotated: bool,
}

/// A PNG of the tab's visible page. A hidden tab is the typed `tab_hidden` refusal at once, on
/// every OS: Chromium paints nothing for it (windowed or off screen), so `Page.captureScreenshot`
/// would wait out the full timeout and fail untyped (task-30, Windows GUI QA r3), and showing
/// the tab to capture it would put it over the one the user sees. The WebView2 capture refuses
/// a hidden controller the same way (`agent::platform::windows::capture_gate`).
pub async fn capture(browser_id: &str) -> Result<BrowserSnapshot, BrowserError> {
    capture_with_options(browser_id, CaptureOptions::default()).await
}

/// Captures a PNG of the tab with optional `full_page`, element `reference` clip, and temporary
/// `annotated` ref badge overlays (which are ALWAYS removed before returning, even on failure).
pub async fn capture_with_options(
    browser_id: &str,
    options: CaptureOptions,
) -> Result<BrowserSnapshot, BrowserError> {
    if !on_screen(browser_id).await {
        return Err(BrowserError::AutomationUnsupported(
            super::limits::AutomationLimit::TabHidden,
        ));
    }
    let clip = if let Some(reference) = options.reference.as_deref() {
        let rect = super::cdp_automation::rect_for_ref(
            browser_id,
            reference,
            options.expect.as_deref(),
        )
        .await?;
        if let Some(expected_origin) = options.expected_origin.as_deref() {
            let live_origin = super::authority::Origin::parse(&rect.url)
                .map(|origin| origin.as_str().to_string())
                .ok();
            let expected = super::authority::Origin::parse(expected_origin)
                .map(|origin| origin.as_str().to_string())
                .ok();
            if live_origin != expected {
                return Err(BrowserError::AutomationSnapshotStale);
            }
        }
        Some(cdp::ScreenshotClip {
            x: rect.page_x,
            y: rect.page_y,
            width: rect.width,
            height: rect.height,
            scale: 1.0,
        })
    } else {
        None
    };

    if options.annotated {
        let raw = eval_isolated(
            browser_id,
            &observe::annotate_script(true, options.full_page),
        )
        .await?;
        let _ = observe::parse_annotate(&raw)?;
    }

    let params = cdp::screenshot_params_with_options(options.full_page, clip);
    let capture_result = cef_engine::devtools(
        browser_id,
        "Page.captureScreenshot",
        params,
        CAPTURE_TIMEOUT,
    )
    .await;

    // ALWAYS remove the ref overlay container even if captureScreenshot failed or timed out.
    if options.annotated {
        let _ = eval_isolated(browser_id, &observe::clear_annotations_script(true)).await;
    }

    let result = capture_result?;
    let (bytes, width, height) = cdp::screenshot_png(&result)?;
    Ok(BrowserSnapshot::new(
        bytes,
        SnapshotFormat::Png,
        width,
        height,
    ))
}

/// A cropped PNG of the viewport region `rect`, captured directly via CDP `Page.captureScreenshot`
/// `clip` so no oversized full-page decode/crop is needed for design-mode element picks.
pub async fn capture_clipped(
    browser_id: &str,
    rect: &cdp::PickedBoundingRect,
) -> Result<BrowserSnapshot, BrowserError> {
    if !on_screen(browser_id).await {
        return Err(BrowserError::AutomationUnsupported(
            super::limits::AutomationLimit::TabHidden,
        ));
    }
    let params = cdp::clip_screenshot_params(rect)?;
    let result = cef_engine::devtools(
        browser_id,
        "Page.captureScreenshot",
        params,
        CAPTURE_TIMEOUT,
    )
    .await?;
    let (bytes, width, height) = cdp::screenshot_png(&result)?;
    Ok(BrowserSnapshot::new(
        bytes,
        SnapshotFormat::Png,
        width,
        height,
    ))
}

/// Prints the tab to a PDF via CDP `Page.printToPDF` and returns the decoded PDF bytes.
pub async fn print_to_pdf(
    browser_id: &str,
    format: Option<&str>,
    landscape: bool,
    print_background: bool,
) -> Result<Vec<u8>, BrowserError> {
    let params = cdp::print_to_pdf_params(format, landscape, print_background)?;
    let result = cef_engine::devtools(browser_id, "Page.printToPDF", params, PDF_TIMEOUT).await?;
    cdp::decode_pdf_result(&result)
}

/// Fills or types a resolved RAM-only secret strictly inside the tab's isolated world,
/// scrubbing any error so the secret never leaks into logs, replies, or errors.
pub async fn secret_fill(
    browser_id: &str,
    reference: Option<&str>,
    expect: Option<&str>,
    mode: crate::browser_cli::SecretFillMode,
    secret_value: &str,
) -> Result<(), BrowserError> {
    if let Some(reference) = reference {
        let expect = expect.ok_or(BrowserError::AutomationSnapshotStale)?;
        if let (Some(key), inner) = observe::split_frame_ref(reference) {
            return super::cdp_automation::secret_fill_in_frame(
                browser_id,
                key,
                inner,
                expect,
                mode,
                secret_value,
            )
            .await;
        }
        let script = match mode {
            crate::browser_cli::SecretFillMode::Fill => {
                observe::secret_fill_script(reference, expect, secret_value)
            }
            crate::browser_cli::SecretFillMode::Type => {
                observe::secret_type_script(reference, expect, secret_value)
            }
        };
        recheck_act(browser_id)?;
        let raw = eval_isolated(browser_id, script.as_str())
            .await
            .map_err(|err| super::secrets::scrub_browser_error(err, secret_value))?;
        return observe::parse_act(&raw)
            .map_err(|err| super::secrets::scrub_browser_error(err, secret_value));
    }
    if mode != crate::browser_cli::SecretFillMode::Type {
        return Err(BrowserError::AutomationFailed(
            "secret fill requires an observed element ref".into(),
        ));
    }
    let script = observe::secret_type_focused_script(secret_value);
    recheck_act(browser_id)?;
    let raw = eval_isolated(browser_id, script.as_str())
        .await
        .map_err(|err| super::secrets::scrub_browser_error(err, secret_value))?;
    observe::parse_act(&raw).map_err(|err| super::secrets::scrub_browser_error(err, secret_value))
}

/// Resolves an observed `<input type="file">` in the isolated world and attaches `staged_path`
/// through `DOM.setFileInputFiles`.
pub async fn upload_file(
    browser_id: &str,
    reference: &str,
    expect: &str,
    staged_path: &str,
) -> Result<(), BrowserError> {
    if observe::split_frame_ref(reference).0.is_some() {
        return Err(BrowserError::AutomationUnsupported(
            super::limits::AutomationLimit::FrameUnsupported,
        ));
    }
    let script = observe::resolve_file_input_script(reference, expect);
    let mut attempt = 0;
    let object_id = loop {
        let context = isolated_context(browser_id).await?;
        let params = json!({
            "expression": script,
            "contextId": context,
            "returnByValue": false,
            "awaitPromise": false,
        });
        match call(browser_id, "Runtime.evaluate", params).await {
            Ok(result) => {
                if let Some(details) = result.get("exceptionDetails") {
                    let message = details
                        .pointer("/exception/description")
                        .and_then(Value::as_str)
                        .or_else(|| details.get("text").and_then(Value::as_str))
                        .unwrap_or("file input lookup failed");
                    if let Some(rest) = message.split("FERRYX_UPLOAD_ERR:").nth(1) {
                        let first_line = rest.lines().next().unwrap_or(rest);
                        let mut parts = first_line.splitn(2, ':');
                        let code = parts.next().unwrap_or("failed");
                        let detail = parts.next().unwrap_or(first_line).to_string();
                        return match code {
                            "stale" | "changed" => Err(BrowserError::AutomationSnapshotStale),
                            "unknown" => Err(BrowserError::AutomationTargetNotFound(detail)),
                            _ => Err(BrowserError::AutomationFailed(detail)),
                        };
                    }
                    return Err(BrowserError::AutomationFailed(message.to_string()));
                }
                let object_id = result
                    .pointer("/result/objectId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        BrowserError::AutomationFailed(
                            "file input resolved to no DOM object".into(),
                        )
                    })?
                    .to_string();
                break object_id;
            }
            Err(BrowserError::AutomationFailed(message))
                if attempt == 0 && cdp::is_lost_context(&message) =>
            {
                forget(browser_id);
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };
    recheck_act(browser_id)?;
    call(
        browser_id,
        "DOM.setFileInputFiles",
        json!({
            "objectId": object_id,
            "files": [staged_path],
        }),
    )
    .await?;
    Ok(())
}

/// Dispatches trusted native input (key, text, or viewport click) over CDP.
pub async fn native_input(
    browser_id: &str,
    action: &crate::browser_cli::BrowserNativeInputAction,
) -> Result<(), BrowserError> {
    use crate::browser_cli::BrowserNativeInputAction as N;
    match action {
        N::Key { key } => {
            let parsed = crate::browser_input::parse_keypress(key)?;
            recheck_act(browser_id)?;
            trusted_input_gate(browser_id).await?;
            for event in cdp::key_events(&parsed) {
                call(browser_id, "Input.dispatchKeyEvent", event).await?;
            }
            Ok(())
        }
        N::Type { text } => {
            recheck_act(browser_id)?;
            observe::parse_act(
                &eval_isolated(browser_id, observe::focused_credential_check_script()).await?,
            )?;
            recheck_act(browser_id)?;
            call(browser_id, "Input.insertText", json!({ "text": text })).await?;
            Ok(())
        }
        N::Click { x, y, click_count } => {
            let (Some(x), Some(y)) = (x.as_f64(), y.as_f64()) else {
                return Err(BrowserError::AutomationFailed(
                    "native click needs finite numeric x and y".into(),
                ));
            };
            if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
                return Err(BrowserError::AutomationFailed(
                    "native click coordinates must be finite and non-negative".into(),
                ));
            }
            let count = click_count.unwrap_or(1).clamp(1, 3);
            recheck_act(browser_id)?;
            let hidden = trusted_input_gate(browser_id).await?;
            for event in cdp::click_events(x, y, count, hidden) {
                call(browser_id, "Input.dispatchMouseEvent", event).await?;
            }
            Ok(())
        }
    }
}

/// Sets Chromium's compositor default background color once per tab (and updates it if the
/// app theme changes) so direct JPEG captures composite transparent pages cleanly without
/// falling back to PNG decode + alpha-blend in Rust.
async fn ensure_background_override(
    browser_id: &str,
    background: [u8; 3],
) -> Result<(), BrowserError> {
    if BG_OVERRIDE.lock().get(browser_id).copied() == Some(background) {
        return Ok(());
    }
    call(
        browser_id,
        "Emulation.setDefaultBackgroundColorOverride",
        json!({
            "color": {
                "r": background[0],
                "g": background[1],
                "b": background[2],
                "a": 1,
            }
        }),
    )
    .await?;
    BG_OVERRIDE
        .lock()
        .insert(browser_id.to_string(), background);
    Ok(())
}

/// One frame of the page for a remote viewer, in the format and within the bounds it asked for.
async fn capture_frame(
    browser_id: &str,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, IpcError> {
    let SnapshotFormat::Jpeg { quality } = options.format else {
        return Ok(capture(browser_id).await?);
    };
    if !on_screen(browser_id).await {
        return Err(
            BrowserError::AutomationUnsupported(super::limits::AutomationLimit::TabHidden).into(),
        );
    }
    let background = cef_engine::page_background();
    ensure_background_override(browser_id, background).await?;
    let result = cef_engine::devtools(
        browser_id,
        "Page.captureScreenshot",
        cdp::screenshot_jpeg_params(quality),
        CAPTURE_TIMEOUT,
    )
    .await?;
    let (bytes, width, height) = cdp::screenshot_jpeg(&result)?;
    let max_width = options.max_width.unwrap_or(width);
    let max_height = options.max_height.unwrap_or(height);
    if width <= max_width && height <= max_height {
        return Ok(BrowserSnapshot::new(bytes, options.format, width, height));
    }
    ferryx_foundation::blocking::run_blocking(move || Ok(resize_jpeg(&bytes, quality, options)?))
        .await
}

/// Downscales an oversized direct JPEG capture (e.g., high-DPI backing scale > 1x) to fit
/// within the viewer's requested bounds without PNG decoding or alpha compositing.
fn resize_jpeg(
    bytes: &[u8],
    quality: u8,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, BrowserError> {
    let failed =
        |error: image::ImageError| BrowserError::AutomationFailed(format!("page frame: {error}"));
    let page =
        image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg).map_err(failed)?;
    let max_width = options.max_width.unwrap_or(page.width());
    let max_height = options.max_height.unwrap_or(page.height());
    let page = if page.width() > max_width || page.height() > max_height {
        page.resize(max_width, max_height, image::imageops::FilterType::Triangle)
    } else {
        page
    };
    let rgb = page.into_rgb8();
    let mut out = Vec::new();
    rgb.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
        &mut out,
        quality.clamp(1, 100),
    ))
    .map_err(failed)?;
    Ok(BrowserSnapshot::new(
        out,
        options.format,
        rgb.width(),
        rgb.height(),
    ))
}

/// The captured page over `background`, within the viewer's bounds: a screen above 1x captures
/// more pixels than those allow.
#[cfg(test)]
fn page_jpeg(
    result: &Value,
    background: [u8; 3],
    quality: u8,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, BrowserError> {
    let failed =
        |error: image::ImageError| BrowserError::AutomationFailed(format!("page frame: {error}"));
    let (png, width, height) = cdp::screenshot_png(result)?;
    let mut page =
        image::load_from_memory_with_format(&png, image::ImageFormat::Png).map_err(failed)?;
    let max_width = options.max_width.unwrap_or(width);
    let max_height = options.max_height.unwrap_or(height);
    if width > max_width || height > max_height {
        page = page.resize(max_width, max_height, image::imageops::FilterType::Triangle);
    }
    let page = page.into_rgba8();
    let mut opaque = image::RgbImage::new(page.width(), page.height());
    for (out, pixel) in opaque.pixels_mut().zip(page.pixels()) {
        let alpha = u32::from(pixel[3]);
        for channel in 0..3 {
            let blended =
                u32::from(pixel[channel]) * alpha + u32::from(background[channel]) * (255 - alpha);
            out[channel] = (blended / 255) as u8;
        }
    }
    let mut bytes = Vec::new();
    opaque
        .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
            &mut bytes,
            quality.max(1),
        ))
        .map_err(failed)?;
    Ok(BrowserSnapshot::new(
        bytes,
        options.format,
        opaque.width(),
        opaque.height(),
    ))
}

/// The shared snapshot trait for one engine tab, so screenshots to a file reuse the same
/// writer as webview tabs. The label argument is ignored: the tab is fixed.
pub struct EngineSnapshotSource<'a> {
    pub browser_id: &'a str,
}

impl BrowserSnapshotSource for EngineSnapshotSource<'_> {
    fn capture_snapshot<'a>(
        &'a self,
        _webview_label: &'a str,
        options: SnapshotOptions,
    ) -> Pin<Box<dyn Future<Output = Result<BrowserSnapshot, IpcError>> + Send + 'a>> {
        Box::pin(capture_frame(self.browser_id, options))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::Arc;

    use serde_json::{json, Value};

    use super::super::fake_cdp::{evaluated, op_of, paint_probe, world, FakeCdp, Reply};
    use super::*;

    const SAVE: &str = "button\nbutton\nSave";

    fn click(reference: &str) -> BrowserAutomationAction {
        BrowserAutomationAction::Click {
            reference: reference.into(),
        }
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png
    }

    /// The JSON the observe script was invoked with, so a test asserts the payload the page sees
    /// rather than a substring of the rendered source.
    fn observe_payload(expression: &str) -> Value {
        let prefix = format!("({})(", observe::OBSERVE_SOURCE);
        let payload = expression
            .strip_prefix(prefix.as_str())
            .and_then(|rest| rest.strip_suffix(')'))
            .expect("an observe script invocation");
        serde_json::from_str(payload).expect("observe invocation JSON")
    }

    #[tokio::test]
    async fn eval_translates_to_runtime_evaluate_in_the_page_world() {
        let cdp = FakeCdp::start("eval", |method, params| {
            match (method, params["expression"].as_str()) {
                ("Runtime.evaluate", Some("document.title")) => {
                    Reply::Ok(json!({ "result": { "type": "string", "value": "Fixture" } }))
                }
                ("Runtime.evaluate", Some("void 0")) => {
                    Reply::Ok(json!({ "result": { "type": "undefined" } }))
                }
                _ => Reply::Ok(json!({
                    "result": { "type": "object" },
                    "exceptionDetails": { "text": "Uncaught", "exception": { "description": "ReferenceError: nope is not defined" } }
                })),
            }
        });
        assert_eq!(
            eval(&cdp.tab, "document.title").await.unwrap(),
            "\"Fixture\""
        );
        assert_eq!(eval(&cdp.tab, "void 0").await.unwrap(), "undefined");
        assert_eq!(
            eval(&cdp.tab, "nope()").await,
            Err(BrowserError::AutomationFailed(
                "ReferenceError: nope is not defined".into()
            ))
        );
        let calls = cdp.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls[0],
            (
                "Runtime.evaluate".to_string(),
                cdp::evaluate_params("document.title")
            )
        );
        // A page script runs in the page's own world: no isolated context is created or named.
        assert!(calls
            .iter()
            .all(|(_, params)| params.get("contextId").is_none()));
    }

    #[tokio::test]
    async fn agent_scripts_run_in_one_cached_isolated_world_of_the_main_frame() {
        let cdp = FakeCdp::start("isolated", |method, params| {
            world(method, 41).unwrap_or_else(|| {
                assert_eq!(
                    params["contextId"], 41,
                    "agent scripts never run in the page world"
                );
                evaluated(json!({ "ok": true }))
            })
        });
        for _ in 0..3 {
            assert_eq!(
                eval_isolated(&cdp.tab, "1").await.unwrap(),
                r#"{"ok":true}"#
            );
        }
        assert_eq!(
            cdp.methods(),
            [
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.evaluate",
                "Runtime.evaluate",
                "Runtime.evaluate"
            ]
        );
        assert_eq!(
            cdp.calls()[1].1,
            json!({ "frameId": "main-frame", "worldName": WORLD_NAME })
        );
        assert!(cdp.calls()[2].1["userGesture"].as_bool().unwrap());

        // A closed tab forgets its world; the next script creates a fresh one.
        forget(&cdp.tab);
        eval_isolated(&cdp.tab, "1").await.unwrap();
        assert_eq!(
            cdp.methods()
                .iter()
                .filter(|method| *method == "Page.createIsolatedWorld")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn a_world_the_last_navigation_destroyed_is_replaced_once() {
        let next = Arc::new(AtomicI64::new(1));
        let worlds = Arc::clone(&next);
        let cdp = FakeCdp::start("navigated", move |method, params| match method {
            "Page.createIsolatedWorld" => {
                Reply::Ok(json!({ "executionContextId": worlds.fetch_add(1, Ordering::SeqCst) }))
            }
            "Runtime.evaluate" if params["contextId"] == 1 => {
                Reply::Fail("Cannot find context with specified id")
            }
            other => world(other, 0).unwrap_or_else(|| evaluated(json!("fresh"))),
        });
        assert_eq!(eval_isolated(&cdp.tab, "1").await.unwrap(), r#""fresh""#);
        let contexts: Vec<Value> = cdp
            .calls()
            .into_iter()
            .filter(|(method, _)| method == "Runtime.evaluate")
            .map(|(_, params)| params["contextId"].clone())
            .collect();
        assert_eq!(contexts, [json!(1), json!(2)]);
        assert_eq!(next.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_world_that_stays_lost_or_any_other_failure_is_not_retried() {
        let lost = FakeCdp::start("lost", |method, _| {
            world(method, 9).unwrap_or(Reply::Fail("Execution context was destroyed."))
        });
        assert_eq!(
            eval_isolated(&lost.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Runtime.evaluate: Execution context was destroyed.".into()
            ))
        );
        assert_eq!(
            lost.expressions().len(),
            2,
            "replaced once, then the failure is returned"
        );

        // An act must never run twice: only a lost context is retried.
        let failing = FakeCdp::start("failing", |method, _| {
            world(method, 9).unwrap_or(Reply::Fail("Internal error"))
        });
        assert_eq!(
            eval_isolated(&failing.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Runtime.evaluate: Internal error".into()
            ))
        );
        assert_eq!(failing.expressions().len(), 1);
    }

    #[tokio::test]
    async fn a_page_without_a_main_frame_or_world_context_is_an_automation_failure() {
        let frameless = FakeCdp::start("frameless", |_, _| Reply::Ok(json!({ "frameTree": {} })));
        assert_eq!(
            eval_isolated(&frameless.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "the page has no main frame".into()
            ))
        );
        let contextless = FakeCdp::start("contextless", |method, _| match method {
            "Page.createIsolatedWorld" => Reply::Ok(json!({})),
            other => world(other, 0).unwrap_or(Reply::Silent),
        });
        assert_eq!(
            eval_isolated(&contextless.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Page.createIsolatedWorld returned no context".into()
            ))
        );
        assert_eq!(contextless.expressions().len(), 0);
    }

    #[tokio::test]
    async fn a_clear_click_is_trusted_mouse_input_at_the_resolved_point() {
        let cdp = FakeCdp::start("click", |method, params| {
            world(method, 3).unwrap_or_else(|| match method {
                "Runtime.evaluate" => {
                    evaluated(json!({ "ok": true, "point": { "x": 40.5, "y": 12.0 } }))
                }
                _ => {
                    assert_eq!(op_of(params), "page");
                    Reply::Ok(json!({}))
                }
            })
        });
        // A tab on screen keeps the hover move (the stand-in registers its tabs hidden).
        assert!(cef_engine::set_visible(&cdp.tab, true));
        act_element(&cdp.tab, &click("d1.1"), SAVE).await.unwrap();
        let expressions = cdp.expressions();
        assert_eq!(
            expressions.len(),
            1,
            "a trusted click runs no page-side click"
        );
        assert!(expressions[0].contains(r#""type":"point""#));
        assert!(expressions[0].contains(r#""ref":"d1.1""#));
        assert!(expressions[0].contains(r#""expect":"button\nbutton\nSave""#));
        assert!(expressions[0].contains(r#""isolated":true"#));
        let mouse: Vec<Value> = cdp
            .calls()
            .into_iter()
            .filter(|(method, _)| method == "Input.dispatchMouseEvent")
            .map(|(_, params)| params)
            .collect();
        assert_eq!(mouse, cdp::mouse_click_events(40.5, 12.0, 1));

        let double = FakeCdp::start("dblclick", |method, _| {
            world(method, 3).unwrap_or_else(|| {
                evaluated(json!({ "ok": true, "point": { "x": 1.0, "y": 2.0 } }))
            })
        });
        assert!(cef_engine::set_visible(&double.tab, true));
        act_element(
            &double.tab,
            &BrowserAutomationAction::Dblclick {
                reference: "d1.1".into(),
            },
            SAVE,
        )
        .await
        .unwrap();
        let mouse: Vec<Value> = double
            .calls()
            .into_iter()
            .filter(|(method, _)| method == "Input.dispatchMouseEvent")
            .map(|(_, params)| params)
            .collect();
        assert_eq!(mouse, cdp::mouse_click_events(1.0, 2.0, 2));
    }

    #[tokio::test]
    async fn a_hidden_tab_click_commits_as_press_and_release_without_the_stalling_hover_move() {
        // Windows GUI QA r4 (todo 33): a hidden engine tab answered the hover move only after
        // Chromium's ~5 s input-ack timeout, so every hidden click failed untyped after 5 s and
        // never pressed. The stand-in never answers a move; the click must still commit. Its
        // document has painted (todo 35's gate admits it), so the input goes out.
        use crate::browser_cli::BrowserNativeInputAction as N;
        let cdp = FakeCdp::start("click-hidden", |method, params| {
            world(method, 3)
                .or_else(|| paint_probe(params, 2))
                .unwrap_or_else(|| match method {
                    "Runtime.evaluate" => {
                        evaluated(json!({ "ok": true, "point": { "x": 40.5, "y": 12.0 } }))
                    }
                    "Input.dispatchMouseEvent" if params["type"] == "mouseMoved" => Reply::Silent,
                    _ => Reply::Ok(json!({})),
                })
        });
        assert!(cef_engine::set_visible(&cdp.tab, false));
        act_element(&cdp.tab, &click("d1.1"), SAVE)
            .await
            .expect("a hidden tab's click commits");
        native_input(
            &cdp.tab,
            &N::Click {
                x: serde_json::Number::from(40),
                y: serde_json::Number::from(60),
                click_count: Some(2),
            },
        )
        .await
        .expect("a hidden tab's native click commits");
        assert!(act(
            &cdp.tab,
            &BrowserAutomationAction::Keypress {
                key: "Enter".into()
            }
        )
        .await
        .expect("a painted hidden tab's key commits"));
        let kinds: Vec<String> = cdp
            .calls()
            .into_iter()
            .filter(|(method, _)| method == "Input.dispatchMouseEvent")
            .map(|(_, params)| params["type"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            kinds,
            [
                "mousePressed",
                "mouseReleased",
                "mousePressed",
                "mouseReleased",
                "mousePressed",
                "mouseReleased"
            ]
        );
        assert_eq!(
            cdp.methods()
                .iter()
                .filter(|method| *method == "Input.dispatchKeyEvent")
                .count(),
            2
        );
        // Each act read the paint timing once, before its first input.
        let probes: Vec<usize> = cdp
            .calls()
            .iter()
            .enumerate()
            .filter(|(_, (_, params))| params["expression"] == cdp::PAINT_PROBE)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(probes.len(), 3);
        let first_input = cdp
            .methods()
            .iter()
            .position(|method| method.starts_with("Input."))
            .expect("input sent");
        assert!(probes[0] < first_input);
    }

    #[tokio::test]
    async fn a_hidden_tab_that_never_painted_refuses_clicks_and_keys_typed_before_any_input() {
        // Windows GUI QA r5 (todo 35): on a hidden engine tab whose document loaded while hidden
        // (no paint entries) every Input call was answered, the act reported `dispatched:true`
        // and Chromium dropped the click or key. The stand-in reports zero paint entries: every
        // trusted click and key is the typed `tab_hidden` refusal and no Input call goes out.
        use super::super::limits::AutomationLimit;
        use crate::browser_cli::BrowserNativeInputAction as N;
        let cdp = FakeCdp::start("never-painted", |method, params| {
            world(method, 5)
                .or_else(|| paint_probe(params, 0))
                .unwrap_or_else(|| match (method, op_of(params)) {
                    ("Runtime.evaluate", "point") => {
                        evaluated(json!({ "ok": true, "point": { "x": 40.5, "y": 12.0 } }))
                    }
                    ("Runtime.evaluate", _) => evaluated(json!({ "ok": true })),
                    _ => Reply::Ok(json!({})),
                })
        });
        assert!(cef_engine::set_visible(&cdp.tab, false));
        let refused = || BrowserError::AutomationUnsupported(AutomationLimit::TabHidden);
        let enter = || BrowserAutomationAction::Keypress {
            key: "Enter".into(),
        };
        let native_click = N::Click {
            x: serde_json::Number::from(40),
            y: serde_json::Number::from(60),
            click_count: Some(1),
        };

        assert_eq!(
            act_element(&cdp.tab, &click("d1.1"), SAVE).await,
            Err(refused())
        );
        assert_eq!(native_input(&cdp.tab, &native_click).await, Err(refused()));
        assert_eq!(act(&cdp.tab, &enter()).await, Err(refused()));
        assert_eq!(
            native_input(&cdp.tab, &N::Key { key: "Tab".into() }).await,
            Err(refused())
        );
        let ipc = IpcError::from(refused());
        assert_eq!(
            ipc.code,
            ferryx_foundation::ipc_error::IpcErrorCode::Unsupported
        );
        assert_eq!(ipc.details, Some(json!({ "reason": "tab_hidden" })));
        assert_eq!(
            cdp.expressions()
                .iter()
                .filter(|expression| *expression == cdp::PAINT_PROBE)
                .count(),
            4,
            "each act read the paint timing"
        );
        assert!(
            !cdp.methods()
                .iter()
                .any(|method| method.starts_with("Input.")),
            "no input reaches a document that would drop it: {:?}",
            cdp.methods()
        );

        // Text insertion is not suppressed on an unpainted document (measured), so it still
        // lands, without a paint probe.
        assert!(act(
            &cdp.tab,
            &BrowserAutomationAction::Type {
                reference: None,
                text: "typed".into()
            }
        )
        .await
        .unwrap());
        assert_eq!(
            cdp.calls()
                .into_iter()
                .filter(|(method, _)| method.starts_with("Input."))
                .collect::<Vec<_>>(),
            [("Input.insertText".to_string(), json!({ "text": "typed" }))]
        );

        // A visible tab is never probed: its click goes out as move, press and release.
        assert!(cef_engine::set_visible(&cdp.tab, true));
        native_input(&cdp.tab, &native_click)
            .await
            .expect("a visible tab's click commits");
        assert_eq!(
            cdp.expressions()
                .iter()
                .filter(|expression| *expression == cdp::PAINT_PROBE)
                .count(),
            4
        );
        assert_eq!(
            cdp.methods()
                .iter()
                .filter(|method| *method == "Input.dispatchMouseEvent")
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn a_covered_click_falls_back_to_the_page_side_action() {
        let cdp = FakeCdp::start("covered", |method, params| {
            world(method, 3).unwrap_or_else(|| match op_of(params) {
                "point" => evaluated(json!({ "ok": true, "point": null })),
                _ => evaluated(json!({ "ok": true })),
            })
        });
        act_element(&cdp.tab, &click("d1.1"), SAVE).await.unwrap();
        let expressions = cdp.expressions();
        assert_eq!(expressions.len(), 2);
        assert!(expressions[1].contains(r#""action":{"type":"click"}"#));
        assert!(expressions[1].contains(r#""expect":"button\nbutton\nSave""#));
        assert!(!cdp
            .methods()
            .iter()
            .any(|method| method.starts_with("Input.")));
    }

    #[tokio::test]
    async fn a_stale_changed_or_unknown_ref_dispatches_no_input() {
        for (name, code, expected) in [
            ("stale-ref", "stale", BrowserError::AutomationSnapshotStale),
            (
                "changed-ref",
                "changed",
                BrowserError::AutomationSnapshotStale,
            ),
            (
                "unknown-ref",
                "unknown",
                BrowserError::AutomationTargetNotFound("no element has this ref".into()),
            ),
            (
                "unsupported-ref",
                "unsupported",
                BrowserError::AutomationFailed("no element has this ref".into()),
            ),
        ] {
            let cdp = FakeCdp::start(name, move |method, _| {
                world(method, 5).unwrap_or_else(|| {
                    evaluated(
                        json!({ "ok": false, "code": code, "message": "no element has this ref" }),
                    )
                })
            });
            for action in [
                click("d1.1"),
                BrowserAutomationAction::Fill {
                    reference: "d1.1".into(),
                    value: "x".into(),
                },
                BrowserAutomationAction::Type {
                    reference: Some("d1.1".into()),
                    text: "x".into(),
                },
            ] {
                assert_eq!(
                    act_element(&cdp.tab, &action, SAVE).await,
                    Err(expected.clone()),
                    "{name} {action:?}"
                );
            }
            assert!(
                !cdp.methods()
                    .iter()
                    .any(|method| method.starts_with("Input.")),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn password_type_refusal_dispatches_no_trusted_input() {
        let cdp = FakeCdp::start("password-blocked", |method, _| {
            world(method, 9).unwrap_or_else(|| {
                evaluated(json!({
                    "ok": false, "code": "BROWSER_CREDENTIAL_BLOCKED"
                }))
            })
        });
        let action = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "secret".into(),
        };
        let error = act_element(&cdp.tab, &action, "input\ntextbox\n")
            .await
            .unwrap_err();
        assert_eq!(
            ferryx_foundation::ipc_error::IpcError::from(error)
                .code
                .to_string(),
            "BROWSER_CREDENTIAL_BLOCKED"
        );
        assert!(!cdp
            .methods()
            .iter()
            .any(|method| method.starts_with("Input.")));
        let action = BrowserAutomationAction::Type {
            reference: None,
            text: "secret".into(),
        };
        assert!(act(&cdp.tab, &action).await.is_err());
        assert!(!cdp
            .methods()
            .iter()
            .any(|method| method.starts_with("Input.")));
    }

    #[tokio::test]
    async fn typing_into_a_ref_focuses_it_then_inserts_trusted_text() {
        let cdp = FakeCdp::start("type-ref", |method, _| {
            world(method, 6).unwrap_or_else(|| match method {
                "Runtime.evaluate" => evaluated(json!({ "ok": true })),
                _ => Reply::Ok(json!({})),
            })
        });
        let action = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "hello".into(),
        };
        act_element(&cdp.tab, &action, "input\ntextbox\n")
            .await
            .unwrap();
        let expressions = cdp.expressions();
        assert_eq!(expressions.len(), 2);
        for (expression, action_type) in expressions.iter().zip(["credentialCheck", "focusBind"]) {
            let payload = observe_payload(expression);
            assert_eq!(payload["op"], "act");
            assert_eq!(payload["action"], json!({ "type": action_type }));
            assert_eq!(payload["ref"], "d1.2");
            assert_eq!(payload["expect"], "input\ntextbox\n");
            assert_eq!(payload["isolated"], true);
        }
        assert_eq!(
            cdp.calls().last().unwrap(),
            &("Input.insertText".to_string(), json!({ "text": "hello" }))
        );
    }

    #[tokio::test]
    async fn redirected_focus_dispatches_no_trusted_input() {
        // focusBind reports BROWSER_FOCUS_REDIRECTED when the page moves focus off the addressed
        // element; insertText must never follow, or the typed text lands in whatever the page
        // redirected focus to.
        let cdp = FakeCdp::start("focus-redirected", |method, params| {
            world(method, 6).unwrap_or_else(|| match method {
                "Runtime.evaluate" => {
                    let payload = observe_payload(params["expression"].as_str().unwrap());
                    match payload["action"]["type"].as_str().unwrap() {
                        "credentialCheck" => evaluated(json!({ "ok": true })),
                        "focusBind" => evaluated(json!({
                            "ok": false,
                            "code": "BROWSER_FOCUS_REDIRECTED",
                            "message": "the page moved focus away from the addressed element",
                        })),
                        other => panic!("unexpected type action: {other}"),
                    }
                }
                _ => Reply::Ok(json!({})),
            })
        });
        let action = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "hello".into(),
        };
        assert_eq!(
            act_element(&cdp.tab, &action, "input\ntextbox\n").await,
            Err(BrowserError::AutomationFailed(
                "the page moved focus away from the addressed element".into()
            ))
        );
        let actions: Vec<Value> = cdp
            .expressions()
            .iter()
            .map(|expression| observe_payload(expression)["action"].clone())
            .collect();
        assert_eq!(
            actions,
            [
                json!({ "type": "credentialCheck" }),
                json!({ "type": "focusBind" })
            ]
        );
        assert!(!cdp
            .methods()
            .iter()
            .any(|method| method.starts_with("Input.")));
    }

    #[tokio::test]
    async fn other_element_actions_run_page_side_and_untargeted_ones_are_refused() {
        let cdp = FakeCdp::start("fill", |method, _| {
            world(method, 7).unwrap_or_else(|| evaluated(json!({ "ok": true })))
        });
        let fill = BrowserAutomationAction::Fill {
            reference: "d1.2".into(),
            value: "a@b.test".into(),
        };
        act_element(&cdp.tab, &fill, "input\ntextbox\n")
            .await
            .unwrap();
        let hover = BrowserAutomationAction::Hover {
            reference: "d1.1".into(),
        };
        act_element(&cdp.tab, &hover, SAVE).await.unwrap();
        let expressions = cdp.expressions();
        assert!(expressions[0].contains(r#""action":{"type":"fill","value":"a@b.test"}"#));
        assert!(expressions[1].contains(r#""action":{"type":"hover"}"#));
        assert!(!cdp
            .methods()
            .iter()
            .any(|method| method.starts_with("Input.")));

        let keypress = BrowserAutomationAction::Keypress {
            key: "Enter".into(),
        };
        assert_eq!(
            act_element(&cdp.tab, &keypress, SAVE).await,
            Err(BrowserError::AutomationFailed(
                "the action addresses no element".into()
            ))
        );
        assert_eq!(cdp.expressions().len(), 2);
    }

    #[tokio::test]
    async fn untargeted_actions_become_trusted_key_and_text_input() {
        let cdp = FakeCdp::start("untargeted", |method, _| {
            world(method, 8).unwrap_or_else(|| match method {
                "Runtime.evaluate" => evaluated(json!({ "ok": true })),
                _ => Reply::Ok(json!({})),
            })
        });
        assert!(cef_engine::set_visible(&cdp.tab, true));
        assert!(act(
            &cdp.tab,
            &BrowserAutomationAction::Keypress {
                key: "Shift+Tab".into()
            }
        )
        .await
        .unwrap());
        assert!(act(
            &cdp.tab,
            &BrowserAutomationAction::Type {
                reference: None,
                text: "typed".into()
            }
        )
        .await
        .unwrap());
        assert!(!act(
            &cdp.tab,
            &BrowserAutomationAction::Scroll {
                reference: None,
                x: None,
                y: Some(200)
            }
        )
        .await
        .unwrap());
        assert!(!act(&cdp.tab, &click("d1.1")).await.unwrap());
        let keys = cdp::key_events(&crate::browser_input::parse_keypress("Shift+Tab").unwrap());
        assert_eq!(
            cdp.calls()
                .into_iter()
                .filter(|(method, _)| method.starts_with("Input."))
                .collect::<Vec<_>>(),
            [
                ("Input.dispatchKeyEvent".to_string(), keys[0].clone()),
                ("Input.dispatchKeyEvent".to_string(), keys[1].clone()),
                ("Input.insertText".to_string(), json!({ "text": "typed" })),
            ]
        );
        // A malformed key is refused before anything reaches the page.
        assert!(matches!(
            act(
                &cdp.tab,
                &BrowserAutomationAction::Keypress {
                    key: "Hyper+x".into()
                }
            )
            .await,
            Err(BrowserError::AutomationFailed(_))
        ));
        assert_eq!(
            cdp.calls()
                .iter()
                .filter(|(method, _)| method.starts_with("Input."))
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn a_viewer_frame_is_a_jpeg_within_its_bounds() {
        use base64::Engine as _;
        let mut jpeg_bytes = Vec::new();
        image::RgbImage::new(800, 600)
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut jpeg_bytes,
                80,
            ))
            .unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
        let bg = cef_engine::page_background();
        let cdp = FakeCdp::start("capture-frame", move |method, params| match method {
            "Emulation.setDefaultBackgroundColorOverride" => {
                assert_eq!(
                    params,
                    &json!({
                        "color": { "r": bg[0], "g": bg[1], "b": bg[2], "a": 1 }
                    })
                );
                Reply::Ok(json!({}))
            }
            "Page.captureScreenshot" => {
                assert_eq!(params["format"], "jpeg");
                assert_eq!(params["quality"], 80);
                assert_eq!(params["fromSurface"], true);
                assert_eq!(params["optimizeForSpeed"], true);
                Reply::Ok(json!({ "data": data }))
            }
            other => panic!("unexpected CDP method: {other}"),
        });
        assert!(cef_engine::set_visible(&cdp.tab, true));
        let source = EngineSnapshotSource {
            browser_id: &cdp.tab,
        };

        // Within bounds: direct JPEG passthrough (exact bytes, no re-encode).
        let exact = source
            .capture_snapshot("", SnapshotOptions::jpeg(80).with_bounds(800, 600))
            .await
            .unwrap();
        assert_eq!((exact.width, exact.height), (800, 600));
        assert_eq!(exact.bytes, jpeg_bytes);

        // Oversized capture: fallback resize fits requested bounds.
        let resized = source
            .capture_snapshot("", SnapshotOptions::jpeg(80).with_bounds(400, 400))
            .await
            .unwrap();
        assert_eq!((resized.width, resized.height), (400, 300));
        let decoded =
            image::load_from_memory_with_format(&resized.bytes, image::ImageFormat::Jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (400, 300));

        // Background color override was sent only once for this tab across both captures.
        assert_eq!(
            cdp.methods(),
            [
                "Emulation.setDefaultBackgroundColorOverride",
                "Page.captureScreenshot",
                "Page.captureScreenshot",
            ]
        );

        // After forget(), a subsequent capture re-applies the background override once.
        forget(&cdp.tab);
        let _ = source
            .capture_snapshot("", SnapshotOptions::jpeg(80).with_bounds(800, 600))
            .await
            .unwrap();
        assert_eq!(
            cdp.methods(),
            [
                "Emulation.setDefaultBackgroundColorOverride",
                "Page.captureScreenshot",
                "Page.captureScreenshot",
                "Emulation.setDefaultBackgroundColorOverride",
                "Page.captureScreenshot",
            ]
        );
    }

    #[test]
    fn a_page_without_a_background_shows_the_tab_colour_not_black() {
        use base64::Engine as _;
        let mut page = image::RgbaImage::new(32, 16);
        for (x, _, pixel) in page.enumerate_pixels_mut() {
            if x >= 16 {
                *pixel = image::Rgba([255, 255, 255, 255]);
            }
        }
        let mut png = Vec::new();
        page.write_with_encoder(image::codecs::png::PngEncoder::new(&mut png))
            .unwrap();
        let result = json!({ "data": base64::engine::general_purpose::STANDARD.encode(&png) });
        let frame = page_jpeg(&result, [120, 120, 120], 100, SnapshotOptions::jpeg(100)).unwrap();
        let decoded = image::load_from_memory(&frame.bytes).unwrap().into_rgb8();
        assert!(decoded.get_pixel(2, 8)[0].abs_diff(120) < 4);
        assert!(decoded.get_pixel(29, 8)[0] > 250);
    }

    #[tokio::test]
    async fn capture_reads_a_png_screenshot_through_the_snapshot_trait() {
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(png(800, 600));
        let cdp = FakeCdp::start("capture", move |method, params| {
            assert_eq!(
                (method, params),
                ("Page.captureScreenshot", &cdp::screenshot_params())
            );
            Reply::Ok(json!({ "data": data }))
        });
        // A tab on screen (the stand-in registers its tabs hidden, as an open of a background
        // tab does).
        assert!(cef_engine::set_visible(&cdp.tab, true));
        let source = EngineSnapshotSource {
            browser_id: &cdp.tab,
        };
        let snapshot = source
            .capture_snapshot("ignored-label", SnapshotOptions::png())
            .await
            .unwrap();
        assert_eq!(
            (snapshot.width, snapshot.height, snapshot.format),
            (800, 600, SnapshotFormat::Png)
        );
        assert_eq!(snapshot.bytes, png(800, 600));

        let broken = FakeCdp::start("capture-broken", |_, _| {
            Reply::Ok(json!({ "data": "aGVsbG8=" }))
        });
        assert!(cef_engine::set_visible(&broken.tab, true));
        let error = EngineSnapshotSource {
            browser_id: &broken.tab,
        }
        .capture_snapshot("ignored-label", SnapshotOptions::png())
        .await
        .expect_err("not a PNG");
        assert_eq!(
            error.code,
            ferryx_foundation::ipc_error::IpcErrorCode::BrowserAutomationFailed
        );
    }

    #[tokio::test]
    async fn a_hidden_tab_capture_is_the_typed_tab_hidden_refusal_and_sends_nothing() {
        // Chromium paints nothing for a hidden tab, so the engine never answers
        // Page.captureScreenshot (Windows GUI QA r3: 15 s, then an untyped failure). The
        // capture is refused with the same typed code as a hidden WebView2, before any call.
        let cdp = FakeCdp::start("capture-hidden", |_, _| Reply::Silent);
        assert!(cef_engine::set_visible(&cdp.tab, false));
        let error = capture(&cdp.tab).await.expect_err("hidden tab");
        assert_eq!(
            error,
            BrowserError::AutomationUnsupported(super::super::limits::AutomationLimit::TabHidden)
        );
        let ipc = IpcError::from(error);
        assert_eq!(
            ipc.code,
            ferryx_foundation::ipc_error::IpcErrorCode::Unsupported
        );
        assert_eq!(ipc.details, Some(json!({ "reason": "tab_hidden" })));
        assert!(cdp.methods().is_empty(), "no CDP call for a hidden tab");

        // A tab on screen is captured: the call goes out.
        let shown = FakeCdp::start("capture-shown", |_, _| Reply::Ok(json!({ "data": "" })));
        assert!(cef_engine::set_visible(&shown.tab, true));
        let _ = capture(&shown.tab).await;
        assert_eq!(shown.methods(), ["Page.captureScreenshot"]);
    }

    /// F3 r2 todo 69: the approval card hides the engine tabs while it is up, and the requester
    /// hears Approve before the closing card shows them again. A capture right after an answer
    /// waits for the tab to come back instead of answering `tab_hidden`.
    #[tokio::test]
    async fn a_capture_right_after_an_approval_waits_for_the_tab_the_card_hid() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let cdp = FakeCdp::start("capture-after-approval", |_, _| {
            Reply::Ok(json!({ "data": "" }))
        });
        assert!(cef_engine::set_visible(&cdp.tab, false));
        super::super::runtime::note_approval_answered(std::time::Instant::now());

        let mut capturing = Box::pin(capture(&cdp.tab));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(capturing.as_mut().poll(&mut cx), Poll::Pending),
            "the capture waits while the card still hides the tab"
        );
        assert!(cdp.methods().is_empty(), "nothing is sent to a hidden tab");

        // The card closed: the pane shows the tab again, and the capture goes out.
        assert!(cef_engine::set_visible(&cdp.tab, true));
        let _ = capturing.await;
        assert_eq!(cdp.methods(), ["Page.captureScreenshot"]);
    }

    #[tokio::test]
    async fn devtools_failures_map_to_typed_errors() {
        // A tab no engine serves.
        assert_eq!(
            eval("fake-cdp-never-opened", "1").await,
            Err(BrowserError::NotFound("fake-cdp-never-opened".into()))
        );
        // An engine tab whose engine is not running.
        cef_engine::fake::orphan_tab("fake-cdp-profile-orphan", "fake-cdp-orphan");
        assert_eq!(
            eval("fake-cdp-orphan", "1").await,
            Err(BrowserError::AutomationFailed(
                "the Chromium engine is not running".into()
            ))
        );
        cef_engine::fake::remove("fake-cdp-profile-orphan");
        // A CDP error carries its method.
        let failing = FakeCdp::start("cdp-error", |_, _| Reply::Fail("Target closed"));
        assert_eq!(
            eval(&failing.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Runtime.evaluate: Target closed".into()
            ))
        );
        // A malformed answer.
        let garbled = FakeCdp::start("garbled", |_, _| Reply::Raw("{not json"));
        assert!(matches!(
            eval(&garbled.tab, "1").await,
            Err(BrowserError::AutomationFailed(message)) if message.starts_with("Runtime.evaluate returned malformed JSON")
        ));
        // The engine dies with the call in flight: the call ends and the tab is gone.
        let dying = FakeCdp::start("dying", |_, _| Reply::Exit);
        assert_eq!(
            eval(&dying.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "the Chromium engine stopped".into()
            ))
        );
        assert!(!cef_engine::is_cef_tab(&dying.tab));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_call_times_out() {
        let silent = FakeCdp::start("silent", |_, _| Reply::Silent);
        assert_eq!(
            eval(&silent.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Runtime.evaluate timed out in the Chromium engine".into()
            ))
        );
    }

    #[tokio::test]
    async fn a_controller_revoked_during_a_click_dispatches_no_input() {
        use super::super::runtime::{admitted_act_fence_for_test, with_state_for_test, ACT_FENCE};
        let tab = "fake-cdp-fenced-click";
        let (controller, fence) = admitted_act_fence_for_test(tab);
        let cdp = FakeCdp::start("fenced-click", move |method, params| {
            world(method, 4).unwrap_or_else(|| match op_of(params) {
                // The desktop user revokes the controller while the act resolves its point.
                "point" => {
                    with_state_for_test(|state| {
                        state.revoke(&controller, std::time::Instant::now())
                    });
                    evaluated(json!({ "ok": true, "point": { "x": 5.0, "y": 6.0 } }))
                }
                _ => Reply::Ok(json!({})),
            })
        });
        assert_eq!(cdp.tab, tab);
        let result = ACT_FENCE
            .scope(fence, act_element(&cdp.tab, &click("d1.1"), SAVE))
            .await;
        match result {
            Err(BrowserError::Authority(error)) => {
                assert_eq!(error.code(), super::super::BROWSER_CONTROLLER_REVOKED);
            }
            other => panic!("expected an authority refusal, got {other:?}"),
        }
        assert_eq!(cdp.expressions().len(), 1, "only the point script ran");
        assert!(!cdp
            .methods()
            .iter()
            .any(|method| method.starts_with("Input.")));
    }

    #[tokio::test]
    async fn upload_file_resolves_file_input_and_dispatches_set_file_input_files() {
        let cdp = FakeCdp::start("upload", |method, _| {
            world(method, 11).unwrap_or_else(|| match method {
                "Runtime.evaluate" => Reply::Ok(json!({
                    "result": { "type": "object", "subtype": "node", "objectId": "obj-file-1" }
                })),
                "DOM.setFileInputFiles" => Reply::Ok(json!({})),
                _ => Reply::Ok(json!({})),
            })
        });
        upload_file(
            &cdp.tab,
            "d1.5",
            "input\nbutton\nChoose File",
            "/tmp/staged-sample.txt",
        )
        .await
        .expect("upload_file succeeds");
        let calls = cdp.calls();
        let set_files = calls
            .iter()
            .find(|(method, _)| method == "DOM.setFileInputFiles")
            .expect("DOM.setFileInputFiles dispatched");
        assert_eq!(set_files.1["objectId"], "obj-file-1");
        assert_eq!(set_files.1["files"], json!(["/tmp/staged-sample.txt"]));
    }

    #[tokio::test]
    async fn native_input_dispatches_trusted_key_click_and_refuses_password_type() {
        use crate::browser_cli::BrowserNativeInputAction as N;
        let cdp = FakeCdp::start("native-input", |method, params| {
            world(method, 12).unwrap_or_else(|| match method {
                "Runtime.evaluate" => {
                    if params
                        .get("expression")
                        .and_then(Value::as_str)
                        .is_some_and(|e| e.contains("BROWSER_CREDENTIAL_BLOCKED"))
                    {
                        evaluated(json!({ "ok": false, "code": "BROWSER_CREDENTIAL_BLOCKED" }))
                    } else {
                        evaluated(json!({ "ok": true }))
                    }
                }
                _ => Reply::Ok(json!({})),
            })
        });
        assert!(cef_engine::set_visible(&cdp.tab, true));
        native_input(&cdp.tab, &N::Key { key: "Tab".into() })
            .await
            .expect("key");
        native_input(
            &cdp.tab,
            &N::Click {
                x: serde_json::Number::from(40),
                y: serde_json::Number::from(60),
                click_count: Some(1),
            },
        )
        .await
        .expect("click");
        let err = native_input(
            &cdp.tab,
            &N::Type {
                text: "secret".into(),
            },
        )
        .await
        .expect_err("password focus must block native type");
        assert!(matches!(
            err,
            BrowserError::Authority(super::super::AuthorityError::CredentialBlocked)
        ));
        assert!(cdp
            .methods()
            .contains(&"Input.dispatchKeyEvent".to_string()));
        assert!(cdp
            .methods()
            .contains(&"Input.dispatchMouseEvent".to_string()));
        assert!(!cdp.methods().contains(&"Input.insertText".to_string()));
    }

    #[tokio::test]
    async fn cookies_come_from_the_engine_jar_with_http_only_ones_kept() {
        let cdp = FakeCdp::start("cookies", |method, _| match method {
            "Network.getCookies" => Reply::Ok(json!({ "cookies": [
                { "name": "sid", "value": "s3cret", "domain": "app.test", "path": "/", "httpOnly": true,
                  "secure": true, "session": true, "expires": -1, "sameSite": "Lax" },
                { "name": "", "value": "nameless" }
            ] })),
            _ => Reply::Ok(json!({})),
        });
        let jar = cookies(&cdp.tab, &["https://app.test/a".into()])
            .await
            .unwrap();
        assert_eq!(jar.len(), 1, "a nameless cookie is skipped");
        assert_eq!(
            (jar[0].name(), jar[0].value(), jar[0].http_only()),
            ("sid", "s3cret", Some(true))
        );
        assert_eq!(jar[0].same_site(), Some(cookie::SameSite::Lax));
        assert_eq!(cdp.calls()[0].1, json!({ "urls": ["https://app.test/a"] }));
        cookies(&cdp.tab, &[]).await.unwrap();
        assert_eq!(
            cdp.calls()[1].1,
            json!({}),
            "no urls reads the current page's cookies"
        );
    }

    #[tokio::test]
    async fn cookie_writes_keep_their_attributes_and_a_refusal_is_an_error() {
        let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refusing = Arc::clone(&refuse);
        let cdp = FakeCdp::start("cookie-writes", move |_, _| {
            Reply::Ok(json!({ "success": !refusing.load(Ordering::SeqCst) }))
        });
        let mut cookie = crate::browser::PersistedCookie {
            name: "sid".into(),
            value: "v".into(),
            domain: None,
            path: None,
            expires_unix: Some(2_000_000_000),
            secure: true,
            http_only: true,
            same_site: Some("strict".into()),
        };
        set_cookie(&cdp.tab, &cookie, "https://app.test/")
            .await
            .unwrap();
        assert_eq!(
            cdp.calls()[0],
            (
                "Network.setCookie".to_string(),
                json!({
                    "name": "sid", "value": "v", "path": "/", "secure": true, "httpOnly": true,
                    "url": "https://app.test/", "expires": 2_000_000_000, "sameSite": "Strict"
                })
            )
        );
        cookie.domain = Some(".app.test".into());
        set_cookie(&cdp.tab, &cookie, "https://app.test/")
            .await
            .unwrap();
        assert_eq!(cdp.calls()[1].1["domain"], ".app.test");
        assert!(
            cdp.calls()[1].1.get("url").is_none(),
            "a domain cookie needs no url"
        );
        refuse.store(true, Ordering::SeqCst);
        assert!(set_cookie(&cdp.tab, &cookie, "https://app.test/")
            .await
            .is_err());

        delete_cookie(&cdp.tab, "sid", "https://app.test/", None, Some("/x"))
            .await
            .unwrap();
        assert_eq!(
            cdp.calls()[3],
            (
                "Network.deleteCookies".to_string(),
                json!({ "name": "sid", "url": "https://app.test/", "path": "/x" })
            )
        );
    }

    #[tokio::test]
    async fn console_and_dialog_capture_are_installed_once_per_tab() {
        let cdp = FakeCdp::start("console-dialog-capture", |method, _| match method {
            "Runtime.evaluate" => Reply::Ok(json!({ "result": { "type": "undefined" } })),
            _ => Reply::Ok(json!({ "identifier": "1" })),
        });
        arm_console(&cdp.tab).await.unwrap();
        arm_console(&cdp.tab).await.unwrap();
        arm_dialogs(&cdp.tab).await.unwrap();
        assert_eq!(
            cdp.methods(),
            [
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate",
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate"
            ]
        );
        assert_eq!(cdp.calls()[0].1["source"], CONSOLE_CAPTURE_SCRIPT);
        assert_eq!(cdp.calls()[2].1["source"], DIALOG_CAPTURE_SCRIPT);
        // Both write the rings the shared drain scripts read.
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("__FERRYX_BROWSER_CONSOLE__"));
        assert!(DIALOG_CAPTURE_SCRIPT.contains("__FERRYX_BROWSER_DIALOGS__"));
        assert!(DIALOG_CAPTURE_SCRIPT.contains("__FERRYX_DIALOG_STATE__"));
        // Arming never answers a dialog for the person: the default policy passes it through.
        assert!(DIALOG_CAPTURE_SCRIPT.contains("policy: 'passthrough'"));
        assert!(!DIALOG_CAPTURE_SCRIPT.contains("policy: 'auto-dismiss'"));

        // A closed tab is armed again when it comes back under the same id.
        forget(&cdp.tab);
        arm_console(&cdp.tab).await.unwrap();
        assert_eq!(cdp.methods().len(), 6);
    }

    /// r4 M: a dialog policy is installed for every new document of the tab, not only the
    /// current one, and a second policy replaces the first one's script instead of stacking.
    #[tokio::test]
    async fn a_dialog_policy_survives_a_new_document_and_replaces_the_previous_one() {
        let next = Arc::new(AtomicI64::new(1));
        let issued = Arc::clone(&next);
        let cdp = FakeCdp::start("policy-new-document", move |method, _| match method {
            "Runtime.evaluate" => Reply::Ok(json!({ "result": { "type": "undefined" } })),
            "Page.addScriptToEvaluateOnNewDocument" => Reply::Ok(
                json!({ "identifier": issued.fetch_add(1, Ordering::SeqCst).to_string() }),
            ),
            _ => Reply::Ok(json!({})),
        });
        set_dialog_policy(&cdp.tab, "auto-accept").await.unwrap();
        set_dialog_policy(&cdp.tab, "auto-dismiss").await.unwrap();
        let calls = cdp.calls();
        let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
        assert_eq!(
            methods,
            [
                // Capture (identifier 1), then the first policy (identifier 2) for new documents
                // and the current one.
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate",
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate",
                // The second policy removes the first one's script before adding its own.
                "Page.removeScriptToEvaluateOnNewDocument",
                "Page.addScriptToEvaluateOnNewDocument",
                "Runtime.evaluate",
            ]
        );
        let source = |index: usize| {
            calls[index].1["source"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        };
        assert!(
            source(2).contains("state.policy = \"auto-accept\""),
            "{}",
            source(2)
        );
        assert_eq!(calls[4].1, json!({ "identifier": "2" }));
        assert!(
            source(5).contains("state.policy = \"auto-dismiss\""),
            "{}",
            source(5)
        );
        // A closed tab forgets its policy script: nothing is removed when it comes back.
        forget(&cdp.tab);
        set_dialog_policy(&cdp.tab, "auto-accept").await.unwrap();
        assert!(
            !cdp.methods()[7..].contains(&"Page.removeScriptToEvaluateOnNewDocument".to_string())
        );
    }

    /// r4 L: a call that times out while the page shows a dialog nobody answers names the dialog.
    #[tokio::test(start_paused = true)]
    async fn a_call_blocked_by_an_open_dialog_says_so() {
        use ferryx_browser_engine_protocol::Event;
        let cdp = FakeCdp::start("dialog-blocking", |_, _| Reply::Silent);
        cef_engine::fake::event(&Event::DialogOpened {
            tab: cdp.tab.clone(),
            kind: "confirm".into(),
            message: "Leave this page?".into(),
        });
        let blocked = eval(&cdp.tab, "1").await;
        assert_eq!(
            blocked,
            Err(BrowserError::DialogBlocking {
                kind: "confirm".into(),
                message: "Leave this page?".into()
            })
        );
        let error = IpcError::from(blocked.unwrap_err());
        assert_eq!(
            serde_json::to_value(&error.code).unwrap(),
            "BROWSER_DIALOG_BLOCKING"
        );
        assert_eq!(
            error.details,
            Some(json!({ "type": "confirm", "message": "Leave this page?" }))
        );
        // Once the dialog closed, a timeout is a plain timeout again.
        cef_engine::fake::event(&Event::DialogClosed {
            tab: cdp.tab.clone(),
        });
        assert_eq!(
            eval(&cdp.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Runtime.evaluate timed out in the Chromium engine".into()
            ))
        );
        // r5: a load that starts takes the old document's dialog with it, even with no
        // DialogClosed from the engine.
        cef_engine::fake::event(&Event::DialogOpened {
            tab: cdp.tab.clone(),
            kind: "alert".into(),
            message: "Hi".into(),
        });
        cef_engine::fake::event(&Event::Loading {
            tab: cdp.tab.clone(),
            loading: true,
            can_go_back: false,
            can_go_forward: false,
            url: None,
        });
        assert_eq!(
            eval(&cdp.tab, "1").await,
            Err(BrowserError::AutomationFailed(
                "Runtime.evaluate timed out in the Chromium engine".into()
            ))
        );
    }

    /// r5: a previous policy script the engine no longer knows (a stale identifier) does not
    /// stop the new policy.
    #[tokio::test]
    async fn a_stale_policy_script_identifier_does_not_fail_the_new_policy() {
        let cdp = FakeCdp::start("stale-policy-script", |method, _| match method {
            "Runtime.evaluate" => Reply::Ok(json!({ "result": { "type": "undefined" } })),
            "Page.removeScriptToEvaluateOnNewDocument" => {
                Reply::Fail("No script with given id found")
            }
            _ => Reply::Ok(json!({ "identifier": "7" })),
        });
        set_dialog_policy(&cdp.tab, "auto-accept").await.unwrap();
        set_dialog_policy(&cdp.tab, "auto-dismiss").await.unwrap();
        let methods = cdp.methods();
        assert_eq!(
            methods[methods.len() - 3..],
            [
                "Page.removeScriptToEvaluateOnNewDocument".to_string(),
                "Page.addScriptToEvaluateOnNewDocument".to_string(),
                "Runtime.evaluate".to_string(),
            ]
        );
    }

    /// r3 C: a failed implicit arm is retried only after the backoff, so the agent commands in
    /// between send nothing and wait for nothing; a success clears the backoff.
    #[tokio::test]
    async fn a_failed_agent_arm_backs_off_per_tab() {
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let failing = Arc::clone(&fail);
        let cdp = FakeCdp::start("arm-backoff", move |method, _| match method {
            _ if failing.load(Ordering::SeqCst) => Reply::Fail("Target closed"),
            "Runtime.evaluate" => Reply::Ok(json!({ "result": { "type": "undefined" } })),
            _ => Reply::Ok(json!({ "identifier": "1" })),
        });
        let start = std::time::Instant::now();
        assert!(arm_dialogs_for_agent_at(&cdp.tab, start).await.is_err());
        assert_eq!(cdp.methods().len(), 1, "the failed arm sent one call");
        // Inside the backoff: nothing is sent, so the command is not delayed.
        assert!(
            arm_dialogs_for_agent_at(&cdp.tab, start + Duration::from_secs(5))
                .await
                .is_ok()
        );
        assert!(
            arm_dialogs_for_agent_at(&cdp.tab, start + Duration::from_secs(29))
                .await
                .is_ok()
        );
        assert_eq!(cdp.methods().len(), 1, "no retry inside the backoff");
        // After it: retried, and this time armed.
        fail.store(false, Ordering::SeqCst);
        arm_dialogs_for_agent_at(&cdp.tab, start + ARM_RETRY_BACKOFF)
            .await
            .unwrap();
        assert_eq!(
            cdp.methods()[1..],
            ["Page.addScriptToEvaluateOnNewDocument", "Runtime.evaluate"]
        );
        assert!(
            !ARM_BACKOFF.lock().contains_key(&cdp.tab),
            "a success clears the backoff"
        );
    }

    fn sample_cookie(i: usize) -> crate::browser::PersistedCookie {
        crate::browser::PersistedCookie {
            name: format!("c{i}"),
            value: format!("v{i}"),
            domain: Some("example.test".into()),
            path: Some("/".into()),
            expires_unix: None,
            secure: true,
            http_only: true,
            same_site: Some("lax".into()),
        }
    }

    #[tokio::test]
    async fn set_cookies_batches_in_chunks_of_256() {
        let cdp = FakeCdp::start("set-cookies-batch", |method, _| match method {
            "Network.setCookies" => Reply::Ok(json!({})),
            other => Reply::Fail(Box::leak(
                format!("unexpected method {other}").into_boxed_str(),
            )),
        });
        assert!(set_cookies(&cdp.tab, &[], "https://example.test/")
            .await
            .is_ok());
        assert!(cdp.methods().is_empty(), "empty slice sends no RPC");

        let cookies: Vec<_> = (0..300).map(sample_cookie).collect();
        set_cookies(&cdp.tab, &cookies, "https://example.test/")
            .await
            .expect("batched cookies");
        let methods = cdp.methods();
        assert_eq!(methods.len(), 2, "300 cookies split into 256 + 44 chunks");
        assert!(methods.iter().all(|m| m == "Network.setCookies"));
    }

    #[tokio::test]
    async fn set_cookies_falls_back_to_per_cookie_when_batch_fails() {
        let cdp = FakeCdp::start("set-cookies-fallback", |method, params| match method {
            "Network.setCookies" => Reply::Fail("malformed cookie in batch"),
            "Network.setCookie" => {
                if params.get("name").and_then(Value::as_str) == Some("c1") {
                    Reply::Ok(json!({ "success": false }))
                } else {
                    Reply::Ok(json!({ "success": true }))
                }
            }
            _ => Reply::Ok(json!({})),
        });
        let cookies: Vec<_> = (0..3).map(sample_cookie).collect();
        let err = set_cookies(&cdp.tab, &cookies, "https://example.test/")
            .await
            .expect_err("malformed cookie surfaces exact error");
        assert!(
            matches!(err, BrowserError::AutomationFailed(ref msg) if msg.contains("'c1'")),
            "unexpected error: {err:?}"
        );
        let methods = cdp.methods();
        assert_eq!(methods[0], "Network.setCookies");
        assert_eq!(methods[1], "Network.setCookie");
        assert_eq!(methods[2], "Network.setCookie");
    }

    #[test]
    fn console_capture_script_bounds_entry_and_ring_size() {
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("MAX_ENTRY_CHARS = 4096"));
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("MAX_RING_CHARS = 2 * 1024 * 1024"));
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("MAX_DEPTH = 4"));
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("MAX_PROPS = 30"));
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("MAX_ARRAY_ITEMS = 20"));
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("[Circular]"));
        assert!(CONSOLE_CAPTURE_SCRIPT.contains("...[truncated]"));
    }

    #[tokio::test]
    async fn design_element_pick_at_point_uses_cdp_clip_screenshot() {
        use base64::Engine as _;
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&80u32.to_be_bytes());
        png.extend_from_slice(&32u32.to_be_bytes());
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let png_b64_reply = png_b64.clone();

        let cdp = FakeCdp::start("design-pick-at-point", move |method, params| match method {
            "Page.getFrameTree" => Reply::Ok(json!({ "frameTree": { "frame": { "id": "F1" } } })),
            "Page.createIsolatedWorld" => Reply::Ok(json!({ "executionContextId": 7 })),
            "Runtime.evaluate" => {
                let picked = json!({
                    "selector": "button.cta",
                    "tagName": "button",
                    "outerHtml": "<button class=\"cta\">Ship</button>",
                    "computedStyles": { "display": "inline-flex", "color": "rgb(255, 255, 255)" },
                    "boundingRect": { "x": 12.0, "y": 24.0, "width": 80.0, "height": 32.0 },
                    "pageUrl": "https://app.example.com/",
                    "pageTitle": "Example App"
                })
                .to_string();
                Reply::Ok(json!({ "result": { "type": "string", "value": picked } }))
            }
            "Page.captureScreenshot" => {
                assert_eq!(params["clip"]["x"], 12.0);
                assert_eq!(params["clip"]["y"], 24.0);
                assert_eq!(params["clip"]["width"], 80.0);
                assert_eq!(params["clip"]["height"], 32.0);
                Reply::Ok(json!({ "data": png_b64_reply }))
            }
            _ => Reply::Ok(json!({})),
        });
        assert!(cef_engine::set_visible(&cdp.tab, true));

        let payload = pick_element_at_point(&cdp.tab, 20.0, 30.0)
            .await
            .expect("pick at point succeeds");
        assert_eq!(payload.selector, "button.cta");
        assert_eq!(payload.tag_name, "button");
        assert_eq!(
            payload.screenshot_png_base64.as_deref(),
            Some(png_b64.as_str())
        );
        assert!(cdp
            .methods()
            .contains(&"Page.captureScreenshot".to_string()));
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_set_cookies_batched() {
        let cdp = FakeCdp::start("bench-set-cookies", |_, _| Reply::Ok(json!({})));
        let cookies: Vec<_> = (0..500).map(sample_cookie).collect();
        let start = std::time::Instant::now();
        set_cookies(&cdp.tab, &cookies, "https://example.test/")
            .await
            .expect("bench cookies");
        let elapsed = start.elapsed();
        println!(
            "10WH_BENCH set_cookies_batched count=500 rpcs={} elapsed_ms={:.3}",
            cdp.methods().len(),
            elapsed.as_secs_f64() * 1000.0
        );
    }

    #[tokio::test]
    async fn annotated_screenshot_always_clears_overlay_even_when_capture_fails() {
        let cdp = FakeCdp::start("annotated-cleanup", |method, params| {
            if let Some(reply) = world(method, 7) {
                return reply;
            }
            match method {
                "Runtime.evaluate" => {
                    let op = params["expression"]
                        .as_str()
                        .map(observe_payload)
                        .and_then(|p| p["op"].as_str().map(str::to_string));
                    match op.as_deref() {
                        Some("annotate") => evaluated(json!({ "ok": true, "count": 3 })),
                        Some("clearAnnotations") => evaluated(json!({ "ok": true })),
                        other => Reply::Fail(Box::leak(
                            format!("unexpected op {other:?}").into_boxed_str(),
                        )),
                    }
                }
                "Page.captureScreenshot" => Reply::Fail("gpu compositor lost"),
                _ => Reply::Ok(json!({})),
            }
        });
        assert!(cef_engine::set_visible(&cdp.tab, true));
        let err = capture_with_options(
            &cdp.tab,
            CaptureOptions {
                full_page: true,
                annotated: true,
                ..CaptureOptions::default()
            },
        )
        .await
        .expect_err("capture failure surfaces");
        assert!(matches!(err, BrowserError::AutomationFailed(_)));
        let ops: Vec<Option<String>> = cdp
            .calls()
            .into_iter()
            .filter(|(m, _)| m == "Runtime.evaluate")
            .map(|(_, p)| {
                p["expression"]
                    .as_str()
                    .map(observe_payload)
                    .and_then(|v| v["op"].as_str().map(str::to_string))
            })
            .collect();
        assert_eq!(
            ops,
            vec![Some("annotate".into()), Some("clearAnnotations".into())],
            "overlay must always be removed after capture failure"
        );
    }

    #[tokio::test]
    async fn print_to_pdf_and_secret_fill_scrub_errors() {
        use base64::Engine as _;
        let sample_pdf = b"%PDF-1.7\n%hello\n".to_vec();
        let encoded_pdf = base64::engine::general_purpose::STANDARD.encode(&sample_pdf);
        let cdp = FakeCdp::start("pdf-and-secret", move |method, _params| {
            if let Some(reply) = world(method, 9) {
                return reply;
            }
            match method {
                "Page.printToPDF" => Reply::Ok(json!({ "data": encoded_pdf })),
                "Runtime.evaluate" => Reply::Fail("script threw with top-secret-xyz"),
                _ => Reply::Ok(json!({})),
            }
        });
        let bytes = print_to_pdf(&cdp.tab, Some("A4"), true, false)
            .await
            .expect("pdf bytes");
        assert_eq!(bytes, sample_pdf);

        let err = secret_fill(
            &cdp.tab,
            Some("d1.1"),
            Some("input\ntextbox\n"),
            crate::browser_cli::SecretFillMode::Fill,
            "top-secret-xyz",
        )
        .await
        .expect_err("failure scrubbed");
        let msg = err.to_string();
        assert!(!msg.contains("top-secret-xyz"), "secret leaked: {msg}");
        assert!(msg.contains("[redacted]"), "{msg}");
    }
}
