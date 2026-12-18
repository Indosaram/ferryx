//! Windows WebView2 trusted input: WebView2 is Chromium, so its DevTools protocol
//! (`ICoreWebView2::CallDevToolsProtocolMethod`) takes the same `Input.*` calls a Chromium engine
//! tab gets, and Chromium marks them trusted. The calls go to this one webview; nothing is posted
//! to the OS input queue, so the user's cursor and other windows are untouched.
//!
//! `Input.dispatchMouseEvent` takes CSS pixels relative to the main frame's viewport, the same
//! space observe.js reports element centers in, so no mapping is applied here.
//!
//! A click on a hidden tab is refused with the typed `tab_hidden` reason before any DevTools call
//! goes out, as on macOS and Linux: a hidden WebView2 (its controller set invisible by
//! `webview.hide()`, or a hidden window above it) has no on-screen hit target for it.

use serde_json::json;

use super::{Step, StepKind};
use crate::browser::BrowserError;

/// The DevTools calls of one step, in order.
pub fn messages(step: &Step) -> Vec<(&'static str, String)> {
    use crate::browser::agent::cdp;
    match step {
        Step::Click { x, y, count } => cdp::mouse_click_events(*x, *y, *count)
            .into_iter()
            .map(|event| ("Input.dispatchMouseEvent", event.to_string()))
            .collect(),
        Step::Key(keypress) => cdp::key_events(keypress)
            .into_iter()
            .map(|event| ("Input.dispatchKeyEvent", event.to_string()))
            .collect(),
        Step::InsertText(text) => vec![("Input.insertText", json!({ "text": text }).to_string())],
    }
}

/// The DevTools calls `dispatch` issues for a step on a tab that is `hidden` or not: a click on a
/// hidden tab is the typed `tab_hidden` refusal and issues nothing; keys and text go to the page's
/// focused element and are issued either way.
pub fn calls(step: &Step, hidden: bool) -> Result<Vec<(&'static str, String)>, BrowserError> {
    if hidden && step.kind() == StepKind::Click {
        return Err(BrowserError::AutomationUnsupported(
            crate::browser::agent::limits::AutomationLimit::TabHidden,
        ));
    }
    Ok(messages(step))
}

/// Whether the user is holding a mouse button right now (`GetAsyncKeyState` high bit).
#[cfg(target_os = "windows")]
pub(super) fn user_holds_a_mouse_button() -> bool {
    use ::windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .into_iter()
        // SAFETY: a plain Win32 query with a valid virtual-key code.
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
}

/// Sends one step to the tab's WebView2 through its DevTools protocol, in order, and waits for
/// the last call. WebView2 runs the calls on its UI thread.
#[cfg(target_os = "windows")]
pub(crate) mod dispatch_impl {
    use ::windows::Win32::Foundation::HWND;
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    use super::super::{await_ui, ui_channel, user_busy_error};
    use super::{calls, user_holds_a_mouse_button, Step};
    use crate::browser::bridge::windows::cdp_chain;
    use crate::browser::BrowserError;

    /// Whether the tab's WebView2 is hidden: its controller is invisible (what `webview.hide()`
    /// sets), or its host window or a window above it is hidden (`IsWindowVisible` is false when
    /// the window or any ancestor lacks `WS_VISIBLE`).
    fn is_hidden(controller: &ICoreWebView2Controller) -> ::windows::core::Result<bool> {
        let mut visible = ::windows::core::BOOL::default();
        // SAFETY: property reads on the UI thread that owns the controller, into live locals.
        unsafe { controller.IsVisible(&mut visible)? };
        if !visible.as_bool() {
            return Ok(true);
        }
        let mut parent = HWND::default();
        unsafe { controller.ParentWindow(&mut parent)? };
        // SAFETY: a plain Win32 query; a destroyed handle answers "not visible".
        Ok(unsafe { IsWindowVisible(parent.0) } == 0)
    }

    pub(crate) async fn dispatch<R: tauri::Runtime>(
        webview: &tauri::Webview<R>,
        step: Step,
    ) -> Result<(), BrowserError> {
        let (reply, wait) = ui_channel();
        webview
            .with_webview(move |platform| {
                if !reply.begin() {
                    return;
                }
                if user_holds_a_mouse_button() {
                    reply.send(Err(user_busy_error()));
                    return;
                }
                let controller = platform.controller();
                let planned = is_hidden(&controller)
                    .map_err(|error| BrowserError::AutomationFailed(error.to_string()))
                    .and_then(|hidden| calls(&step, hidden));
                let messages = match planned {
                    Ok(messages) => messages,
                    Err(error) => return reply.send(Err(error)),
                };
                match unsafe { controller.CoreWebView2() } {
                    Ok(core) => cdp_chain(
                        core,
                        messages
                            .into_iter()
                            .map(|message| (message, None))
                            .collect(),
                        Box::new(move |result| {
                            reply.send(result.map_err(BrowserError::AutomationFailed));
                        }),
                    ),
                    Err(error) => {
                        reply.send(Err(BrowserError::AutomationFailed(error.to_string())))
                    }
                }
            })
            .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
        await_ui(wait, "input in WebView2").await
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::ipc::browser::parse_keypress;

    fn parsed(messages: &[(&'static str, String)]) -> Vec<(&'static str, Value)> {
        messages
            .iter()
            .map(|(method, params)| (*method, serde_json::from_str(params).unwrap()))
            .collect()
    }

    #[test]
    fn a_click_is_a_trusted_mouse_move_press_and_release_in_css_pixels() {
        let calls = parsed(&messages(&Step::Click {
            x: 12.5,
            y: 40.0,
            count: 1,
        }));
        assert!(calls
            .iter()
            .all(|(method, _)| *method == "Input.dispatchMouseEvent"));
        let kinds: Vec<&str> = calls
            .iter()
            .map(|(_, params)| params["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["mouseMoved", "mousePressed", "mouseReleased"]);
        assert_eq!(
            (calls[1].1["x"].as_f64(), calls[1].1["y"].as_f64()),
            (Some(12.5), Some(40.0))
        );
        assert_eq!(calls[1].1["button"], "left");
    }

    #[test]
    fn a_background_tab_click_is_the_typed_tab_hidden_refusal_and_issues_no_devtools_call() {
        // The commit-or-typed-refusal guarantee (act-semantics.md), the same refusal macOS and
        // Linux give: a trusted click on a hidden WebView2 is refused with the typed
        // `tab_hidden` code before any DevTools call is planned - never a call left unanswered
        // until a generic timeout.
        for count in [1, 2] {
            let click = Step::Click {
                x: 40.0,
                y: 12.0,
                count,
            };
            let error = calls(&click, true).expect_err("a hidden tab has no hit target");
            assert_eq!(
                error,
                BrowserError::AutomationUnsupported(
                    crate::browser::agent::limits::AutomationLimit::TabHidden
                )
            );
            assert_eq!(
                error.to_string(),
                "Unsupported: the tab is hidden; show it before a trusted click"
            );
            let ipc = crate::ipc::error::IpcError::from(error);
            assert_eq!(ipc.code, crate::ipc::error::IpcErrorCode::Unsupported);
            assert_eq!(ipc.details, Some(serde_json::json!({ "reason": "tab_hidden" })));
        }
    }

    #[test]
    fn a_visible_tab_click_and_background_keys_and_text_are_issued_unchanged() {
        let click = Step::Click {
            x: 12.5,
            y: 40.0,
            count: 1,
        };
        assert_eq!(calls(&click, false).unwrap(), messages(&click));
        // Keys and text go to the page's focus, not a hit-tested point: a background tab gets
        // them as a visible one does.
        let key = Step::Key(parse_keypress("Enter").unwrap());
        let text = Step::InsertText("hi".into());
        for step in [key, text] {
            assert_eq!(calls(&step, true).unwrap(), messages(&step));
            assert_eq!(calls(&step, false).unwrap(), messages(&step));
        }
    }

    #[test]
    fn a_keypress_is_a_key_down_and_up_and_text_is_one_insert() {
        let calls = parsed(&messages(&Step::Key(
            parse_keypress("Control+Shift+ArrowRight").unwrap(),
        )));
        assert_eq!(calls.len(), 2);
        assert!(calls
            .iter()
            .all(|(method, _)| *method == "Input.dispatchKeyEvent"));
        assert_eq!(calls[0].1["modifiers"], 2 | 8);
        assert_eq!(calls[1].1["type"], "keyUp");
        let insert = parsed(&messages(&Step::InsertText("héllo \"x\"".into())));
        assert_eq!(
            insert,
            [(
                "Input.insertText",
                serde_json::json!({ "text": "héllo \"x\"" })
            )]
        );
    }
}
