//! Windows WebView2 trusted input: WebView2 is Chromium, so its DevTools protocol
//! (`ICoreWebView2::CallDevToolsProtocolMethod`) takes the same `Input.*` calls a Chromium engine
//! tab gets, and Chromium marks them trusted. The calls go to this one webview; nothing is posted
//! to the OS input queue, so the user's cursor and other windows are untouched.
//!
//! `Input.dispatchMouseEvent` takes CSS pixels relative to the main frame's viewport, the same
//! space observe.js reports element centers in, so no mapping is applied here.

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
    use super::{messages, user_holds_a_mouse_button, Step};
    use crate::browser::bridge::windows::cdp_chain;
    use crate::browser::BrowserError;

    pub(crate) async fn dispatch<R: tauri::Runtime>(
        webview: &tauri::Webview<R>,
        step: Step,
    ) -> Result<(), BrowserError> {
        let messages = messages(&step);
        let (sender, receiver) = tokio::sync::oneshot::channel::<Result<(), BrowserError>>();
        webview
            .with_webview(move |platform| {
                if user_holds_a_mouse_button() {
                    let _ = sender.send(Err(super::super::user_busy_error()));
                    return;
                }
                match unsafe { platform.controller().CoreWebView2() } {
                    Ok(core) => cdp_chain(
                        core,
                        messages
                            .into_iter()
                            .map(|message| (message, None))
                            .collect(),
                        Box::new(move |result| {
                            let _ = sender.send(result.map_err(BrowserError::AutomationFailed));
                        }),
                    ),
                    Err(error) => {
                        let _ = sender.send(Err(BrowserError::AutomationFailed(error.to_string())));
                    }
                }
            })
            .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
        super::super::await_ui(receiver, "input in WebView2").await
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
