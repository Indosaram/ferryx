//! Password vault hooks inside the engine, over each browser's own DevTools channel (no
//! remote-debugging port).
//!
//! At creation every browser gets the shared login-capture script registered for new documents
//! in the `ferryx-vault` isolated world, plus a binding that exists only in that world. Page
//! script cannot enter the world, so a `Runtime.bindingCalled` for the binding comes from the
//! capture script; it is accepted only from the main frame's vault context and forwarded to
//! Ferryx as `Event::FormSubmitted`. Ferryx binds the payload to the tab's origin again.
//! `Command::Fill` evaluates the fill script in the main frame's vault context only, so a
//! cross-origin iframe never receives a secret; the script also re-checks the origin itself.

use cef::*;
use ferryx_browser_engine_protocol::{
    Event, VAULT_BINDING_NAME, VAULT_CAPTURE_SCRIPT, VAULT_WORLD_NAME, json_string,
};
use serde_json::Value;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

#[derive(Default)]
struct VaultState {
    /// Keeps the DevTools observer registered for the browser's lifetime; dropped with the state.
    _registration: Option<Registration>,
    main_frame: Option<String>,
    /// Frame id -> execution context id of its `ferryx-vault` world.
    contexts: HashMap<String, i64>,
    frame_tree_request: Option<i32>,
}

thread_local! {
    static STATES: RefCell<HashMap<i32, VaultState>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<i32> = const { Cell::new(1_000_000) };
}

fn next_id() -> i32 {
    let id = NEXT_ID.get();
    NEXT_ID.set(id.wrapping_add(1).max(1_000_000));
    id
}

/// Sends one DevTools method; returns its message id.
fn send(browser: &Browser, method: &str, params: &str) -> Option<i32> {
    let host = browser.host()?;
    let id = next_id();
    let message = format!(
        "{{\"id\":{id},\"method\":{},\"params\":{params}}}",
        json_string(method)
    );
    (host.send_dev_tools_message(Some(message.as_bytes())) != 0).then_some(id)
}

/// Registers the capture script and binding for `browser` (UI thread, at creation).
pub(super) fn attach(browser: &mut Browser) {
    let Some(host) = browser.host() else { return };
    let key = browser.identifier();
    if STATES.with_borrow(|states| states.contains_key(&key)) {
        return;
    }
    let mut observer = VaultObserver::new();
    let registration = host.add_dev_tools_message_observer(Some(&mut observer));
    STATES.with_borrow_mut(|states| {
        states.insert(
            key,
            VaultState {
                _registration: registration,
                ..Default::default()
            },
        )
    });
    let browser = browser.clone();
    send(&browser, "Page.enable", "{}");
    send(&browser, "Runtime.enable", "{}");
    send(
        &browser,
        "Runtime.addBinding",
        &format!(
            "{{\"name\":{},\"executionContextName\":{}}}",
            json_string(VAULT_BINDING_NAME),
            json_string(VAULT_WORLD_NAME)
        ),
    );
    send(
        &browser,
        "Page.addScriptToEvaluateOnNewDocument",
        &format!(
            "{{\"source\":{},\"worldName\":{}}}",
            json_string(VAULT_CAPTURE_SCRIPT),
            json_string(VAULT_WORLD_NAME)
        ),
    );
    let request = send(&browser, "Page.getFrameTree", "{}");
    STATES.with_borrow_mut(|states| {
        if let Some(state) = states.get_mut(&key) {
            state.frame_tree_request = request;
        }
    });
}

pub(super) fn detach(browser: &mut Browser) {
    let key = browser.identifier();
    STATES.with_borrow_mut(|states| states.remove(&key));
}

/// Evaluates `script` in the main frame's vault world of `browser`.
pub(super) fn fill(browser: &Browser, script: &str) {
    let key = browser.identifier();
    let context = STATES.with_borrow(|states| {
        let state = states.get(&key)?;
        let main = state.main_frame.as_ref()?;
        state.contexts.get(main).copied()
    });
    let Some(context) = context else {
        eprintln!("ferryx-engine: no vault world in this page yet; fill skipped");
        return;
    };
    send(
        browser,
        "Runtime.evaluate",
        &format!(
            "{{\"expression\":{},\"contextId\":{context},\"returnByValue\":true}}",
            json_string(script)
        ),
    );
}

fn with_state<T>(browser: &Browser, f: impl FnOnce(&mut VaultState) -> T) -> Option<T> {
    let key = browser.identifier();
    STATES.with_borrow_mut(|states| states.get_mut(&key).map(f))
}

fn on_event(browser: &mut Browser, method: &str, params: &Value) {
    match method {
        "Page.frameNavigated" => {
            let frame = &params["frame"];
            if frame.get("parentId").is_none()
                && let Some(id) = frame["id"].as_str()
            {
                with_state(browser, |state| state.main_frame = Some(id.to_string()));
            }
        }
        "Runtime.executionContextCreated" => {
            let context = &params["context"];
            if context["name"].as_str() == Some(VAULT_WORLD_NAME)
                && let (Some(id), Some(frame)) = (
                    context["id"].as_i64(),
                    context["auxData"]["frameId"].as_str(),
                )
            {
                with_state(browser, |state| {
                    state.contexts.insert(frame.to_string(), id)
                });
            }
        }
        "Runtime.executionContextDestroyed" => {
            if let Some(id) = params["executionContextId"].as_i64() {
                with_state(browser, |state| {
                    state.contexts.retain(|_, context| *context != id)
                });
            }
        }
        "Runtime.executionContextsCleared" => {
            with_state(browser, |state| state.contexts.clear());
        }
        "Runtime.bindingCalled" => {
            if params["name"].as_str() != Some(VAULT_BINDING_NAME) {
                return;
            }
            let from_main = with_state(browser, |state| {
                let main = state.main_frame.as_ref()?;
                Some(state.contexts.get(main).copied() == params["executionContextId"].as_i64())
            })
            .flatten()
            .unwrap_or(false);
            let Some(payload) = params["payload"].as_str() else {
                return;
            };
            if !from_main || payload.len() > 8 * 1024 {
                return;
            }
            if let Some(super::Key::Tab(tab)) = super::key_of(browser) {
                super::emit(Event::FormSubmitted {
                    tab,
                    payload: payload.to_string(),
                });
            }
        }
        // The same channel (Page.enable above) tells Ferryx a page dialog is blocking the tab,
        // so an agent call that times out behind it can say why.
        "Page.javascriptDialogOpening" => {
            if let Some(super::Key::Tab(tab)) = super::key_of(browser) {
                let kind = params["type"].as_str().unwrap_or("alert").to_string();
                let message: String = params["message"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(1024)
                    .collect();
                super::emit(Event::DialogOpened { tab, kind, message });
            }
        }
        "Page.javascriptDialogClosed" => {
            if let Some(super::Key::Tab(tab)) = super::key_of(browser) {
                super::emit(Event::DialogClosed { tab });
            }
        }
        _ => {}
    }
}

/// Returns whether `VaultObserver` handles `method` at all.
/// Checking this before `serde_json::from_slice` avoids parsing hundreds of unrelated CDP events
/// (network, DOM, console, animation, etc.) on every tab.
fn is_handled_vault_event(method: &str) -> bool {
    matches!(
        method,
        "Page.frameNavigated"
            | "Runtime.executionContextCreated"
            | "Runtime.executionContextDestroyed"
            | "Runtime.executionContextsCleared"
            | "Runtime.bindingCalled"
            | "Page.javascriptDialogOpening"
            | "Page.javascriptDialogClosed"
    )
}

/// Returns whether a handled vault event reads fields from its JSON `params`.
fn vault_event_needs_params(method: &str) -> bool {
    matches!(
        method,
        "Page.frameNavigated"
            | "Runtime.executionContextCreated"
            | "Runtime.executionContextDestroyed"
            | "Runtime.bindingCalled"
            | "Page.javascriptDialogOpening"
    )
}

/// Pre-filters by `method` before parsing `params`. Returns `None` for unhandled events so
/// `serde_json::from_slice` is never invoked on unrelated CDP traffic.
fn parse_vault_event_params(method: &str, params: Option<&[u8]>) -> Option<Value> {
    if !is_handled_vault_event(method) {
        return None;
    }
    if !vault_event_needs_params(method) {
        return Some(Value::Null);
    }
    Some(
        params
            .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
            .unwrap_or(Value::Null),
    )
}

/// Pre-filters CDP method results by `success` and expected `frame_tree_request` id before
/// parsing `result`, avoiding full DOM parses of multi-MB screenshots or response bodies.
fn parse_vault_method_result(
    expected_frame_tree_request: Option<i32>,
    message_id: i32,
    success: i32,
    result: Option<&[u8]>,
) -> Option<Value> {
    if success == 0 || expected_frame_tree_request != Some(message_id) {
        return None;
    }
    result.and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
}

fn on_result(browser: &mut Browser, message_id: i32, result: &Value) {
    let expected = with_state(browser, |state| state.frame_tree_request).flatten();
    if expected == Some(message_id) {
        with_state(browser, |state| {
            state.frame_tree_request = None;
            if let Some(id) = result["frameTree"]["frame"]["id"].as_str() {
                state.main_frame.get_or_insert_with(|| id.to_string());
            }
        });
    }
}

wrap_dev_tools_message_observer! {
    struct VaultObserver;

    impl DevToolsMessageObserver {
        fn on_dev_tools_event(&self, browser: Option<&mut Browser>, method: Option<&CefString>, params: Option<&[u8]>) {
            let (Some(browser), Some(method)) = (browser, method) else { return };
            let method = method.to_string();
            let Some(params) = parse_vault_event_params(&method, params) else { return };
            on_event(browser, &method, &params);
        }

        fn on_dev_tools_method_result(
            &self,
            browser: Option<&mut Browser>,
            message_id: ::std::os::raw::c_int,
            success: ::std::os::raw::c_int,
            result: Option<&[u8]>,
        ) {
            let Some(browser) = browser else { return };
            if success == 0 {
                return;
            }
            let expected = with_state(browser, |state| state.frame_tree_request).flatten();
            if let Some(result) = parse_vault_method_result(expected, message_id, success, result) {
                on_result(browser, message_id, &result);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unhandled_events_skip_json_parsing_even_on_corrupt_or_huge_payloads() {
        let corrupt = b"{not valid json at all";
        let huge = format!(r#"{{"data":"{}"}}"#, "A".repeat(2 * 1024 * 1024));
        for method in [
            "Network.dataReceived",
            "Network.responseReceived",
            "DOM.documentUpdated",
            "Runtime.consoleAPICalled",
            "Animation.animationCreated",
        ] {
            assert_eq!(parse_vault_event_params(method, Some(corrupt)), None);
            assert_eq!(
                parse_vault_event_params(method, Some(huge.as_bytes())),
                None
            );
        }
        // Param-less handled events return Value::Null without parsing.
        assert_eq!(
            parse_vault_event_params("Runtime.executionContextsCleared", Some(corrupt)),
            Some(Value::Null)
        );
        assert_eq!(
            parse_vault_event_params("Page.javascriptDialogClosed", Some(corrupt)),
            Some(Value::Null)
        );
        // Handled events with params still parse cleanly.
        let parsed =
            parse_vault_event_params("Page.frameNavigated", Some(br#"{"frame":{"id":"F1"}}"#))
                .expect("handled event must parse");
        assert_eq!(parsed["frame"]["id"].as_str(), Some("F1"));
    }

    #[test]
    fn method_result_prefilter_skips_non_matching_ids_and_failures() {
        let screenshot = format!(r#"{{"data":"{}"}}"#, "B".repeat(2 * 1024 * 1024));
        assert_eq!(
            parse_vault_method_result(None, 42, 1, Some(screenshot.as_bytes())),
            None
        );
        assert_eq!(
            parse_vault_method_result(Some(1_000_000), 42, 1, Some(screenshot.as_bytes())),
            None
        );
        assert_eq!(
            parse_vault_method_result(Some(1_000_000), 1_000_000, 0, Some(screenshot.as_bytes())),
            None
        );
        let frame_tree = br#"{"frameTree":{"frame":{"id":"MAIN-FRAME"}}}"#;
        let parsed = parse_vault_method_result(Some(1_000_000), 1_000_000, 1, Some(frame_tree))
            .expect("matching frame_tree_request must parse");
        assert_eq!(
            parsed["frameTree"]["frame"]["id"].as_str(),
            Some("MAIN-FRAME")
        );
    }

    #[ignore = "10WH benchmark"]
    #[test]
    fn bench_10wh_vault_observer_prefilter() {
        use std::hint::black_box;
        use std::time::Instant;

        let event_payload = format!(
            r#"{{"requestId":"r1","timestamp":12345.67,"body":"{}"}}"#,
            "x".repeat(1024)
        );
        let screenshot_payload = format!(r#"{{"data":"{}"}}"#, "A".repeat(2 * 1024 * 1024));
        let response_payload = format!(r#"{{"body":"{}"}}"#, "B".repeat(1024 * 1024));

        let rounds = 10;
        let before_start = Instant::now();
        let mut before_parsed = 0usize;
        for _ in 0..rounds {
            for _ in 0..500 {
                if serde_json::from_slice::<Value>(black_box(event_payload.as_bytes())).is_ok() {
                    before_parsed += 1;
                }
            }
            for _ in 0..10 {
                if serde_json::from_slice::<Value>(black_box(screenshot_payload.as_bytes())).is_ok()
                {
                    before_parsed += 1;
                }
                if serde_json::from_slice::<Value>(black_box(response_payload.as_bytes())).is_ok() {
                    before_parsed += 1;
                }
            }
        }
        let before_ms = before_start.elapsed().as_secs_f64() * 1000.0;

        let after_start = Instant::now();
        let mut after_parsed = 0usize;
        for _ in 0..rounds {
            for _ in 0..500 {
                if parse_vault_event_params(
                    black_box("Network.dataReceived"),
                    Some(black_box(event_payload.as_bytes())),
                )
                .is_some()
                {
                    after_parsed += 1;
                }
            }
            for i in 0..10 {
                if parse_vault_method_result(
                    Some(1_000_000),
                    black_box(i),
                    1,
                    Some(black_box(screenshot_payload.as_bytes())),
                )
                .is_some()
                {
                    after_parsed += 1;
                }
                if parse_vault_method_result(
                    Some(1_000_000),
                    black_box(100 + i),
                    1,
                    Some(black_box(response_payload.as_bytes())),
                )
                .is_some()
                {
                    after_parsed += 1;
                }
            }
        }
        let after_ms = after_start.elapsed().as_secs_f64() * 1000.0;
        let speedup = before_ms / after_ms.max(0.0001);
        println!(
            "10WH_BENCH vault_observer_prefilter before_ms={before_ms:.3} after_ms={after_ms:.3} speedup={speedup:.1}x before_parsed={before_parsed} after_parsed={after_parsed}"
        );
        assert_eq!(after_parsed, 0);
    }
}
