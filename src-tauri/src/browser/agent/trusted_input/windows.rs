//! Windows WebView2 trusted input: WebView2 is Chromium, so its DevTools protocol
//! (`ICoreWebView2::CallDevToolsProtocolMethod`) takes the same `Input.*` calls a Chromium engine
//! tab gets, and Chromium marks them trusted. The calls go to this one webview; nothing is posted
//! to the OS input queue, so the user's cursor and other windows are untouched.
//!
//! `Input.dispatchMouseEvent` takes CSS pixels relative to the main frame's viewport, the same
//! space observe.js reports element centers in, so no mapping is applied here.
//!
//! A background tab commits like a visible one. On a hidden controller (what `webview.hide()`
//! sets) Chromium answers a hover `mouseMoved` only after its 5 s input-ack timeout, while
//! press and release are answered at once and still click the element with `isTrusted`
//! (measured on WebView2, task-24 evidence), so a hidden tab's click is sent without the move.

use serde_json::json;

use super::Step;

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

/// The DevTools calls `dispatch` issues for a step on a tab whose controller is `hidden` or
/// not: a hidden tab's click drops the hover move (see the module docs), everything else is
/// `messages` unchanged.
pub fn calls(step: &Step, hidden: bool) -> Vec<(&'static str, String)> {
    match step {
        Step::Click { x, y, count } if hidden => {
            crate::browser::agent::cdp::mouse_click_events(*x, *y, *count)
                .into_iter()
                .filter(|event| event["type"] != "mouseMoved")
                .map(|event| ("Input.dispatchMouseEvent", event.to_string()))
                .collect()
        }
        _ => messages(step),
    }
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
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller;

    use super::super::{await_ui, ui_channel, user_busy_error};
    use super::{calls, user_holds_a_mouse_button, Step};
    use crate::browser::bridge::windows::cdp_chain;
    use crate::browser::BrowserError;

    /// Whether the tab's controller is hidden (what `webview.hide()` sets). A hidden host window
    /// alone stalls neither the hover move nor a capture (measured), so only the controller is
    /// read. The snapshot capture (`agent::platform::windows`) reads the same flag.
    pub(crate) fn is_hidden(controller: &ICoreWebView2Controller) -> ::windows::core::Result<bool> {
        let mut visible = ::windows::core::BOOL::default();
        // SAFETY: a property read on the UI thread that owns the controller, into a live local.
        unsafe { controller.IsVisible(&mut visible)? };
        Ok(!visible.as_bool())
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
                let messages = match is_hidden(&controller) {
                    Ok(hidden) => calls(&step, hidden),
                    Err(error) => {
                        return reply.send(Err(BrowserError::AutomationFailed(error.to_string())))
                    }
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
    fn a_background_tab_click_commits_as_press_and_release_without_the_stalling_hover_move() {
        // The commit-or-typed-refusal guarantee (act-semantics.md): a hidden WebView2 answers
        // the hover move only after Chromium's 5 s input-ack timeout - the generic UI timeout F4
        // found - while press and release commit at once, so a hidden tab's click sends no move.
        for count in [1, 2] {
            let click = Step::Click {
                x: 40.0,
                y: 12.0,
                count,
            };
            let hidden = parsed(&calls(&click, true));
            let kinds: Vec<&str> = hidden
                .iter()
                .map(|(_, params)| params["type"].as_str().unwrap())
                .collect();
            let expected: &[&str] = if count == 1 {
                &["mousePressed", "mouseReleased"]
            } else {
                &[
                    "mousePressed",
                    "mouseReleased",
                    "mousePressed",
                    "mouseReleased",
                ]
            };
            assert_eq!(kinds, expected, "count {count}");
            // The same press/release a visible tab gets, only the move is gone.
            let visible = parsed(&calls(&click, false));
            assert_eq!(visible[0].1["type"], "mouseMoved");
            assert_eq!(hidden.as_slice(), &visible[1..]);
        }
    }

    #[test]
    fn keys_and_text_are_issued_unchanged_on_a_background_tab() {
        let click = Step::Click {
            x: 12.5,
            y: 40.0,
            count: 1,
        };
        assert_eq!(calls(&click, false), messages(&click));
        // Keys and text go to the page's focus, not a hit-tested point (measured to commit on a
        // hidden WebView2 at once).
        let key = Step::Key(parse_keypress("Enter").unwrap());
        let text = Step::InsertText("hi".into());
        for step in [key, text] {
            assert_eq!(calls(&step, true), messages(&step));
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
