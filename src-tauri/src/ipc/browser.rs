use crate::browser::{
    browser_find_script, browser_guest_bridge_script, browser_media_control_script_at,
    cookie_from_imported, download_url_to_path, parse_browser_find_callback,
    parse_browser_guest_action, parse_cookie_file, BrowserAutomationAction,
    BrowserAutomationRequest, BrowserAutomationSnapshot, BrowserAutomationTarget,
    BrowserDialogEntry, BrowserDialogHandleRequest, BrowserDialogPolicyRequest,
    BrowserDownloadRequest, BrowserDownloadRequestedPayload, BrowserElementPickedPayload,
    BrowserError, BrowserFindResult, BrowserGuestAction, BrowserLinkClickedPayload, BrowserManager,
    BrowserMediaControlResult, BrowserOpenRequestedPayload, BrowserPageFocusedPayload,
    BrowserProfileId, BrowserSessionSummary, BrowserShortcutRequestedPayload, BrowserState,
    BrowserStateChangedPayload, CreateBrowserRequest, ImportBrowserCookiesRequest,
    ImportBrowserCookiesResult, ImportInstalledBrowserCookiesRequest,
    ImportInstalledBrowserCookiesResult, InstalledCookieImportBlock, LogicalRect,
    MediaControlAction, SnapshotOptions, BROWSER_CLEAR_FIND_SCRIPT,
    BROWSER_DOWNLOAD_REQUESTED_EVENT, BROWSER_ELEMENT_PICKED_EVENT, BROWSER_LINK_CLICKED_EVENT,
    BROWSER_OPEN_REQUESTED_EVENT, BROWSER_PAGE_FOCUSED_EVENT, BROWSER_SHORTCUT_REQUESTED_EVENT,
};
use crate::ipc::error::{IpcError, IpcErrorCode};
use base64::Engine;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::webview::PageLoadEvent;
use tauri::{AppHandle, Emitter, Manager, State};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutomationSnapshotResult {
    pub(crate) elements: Vec<AutomationSnapshotElement>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AutomationSnapshotElement {
    pub(crate) reference: String,
    pub(crate) selector: String,
    pub(crate) role: String,
    pub(crate) name: String,
    pub(crate) tag_name: String,
}

pub(crate) const AUTOMATION_SNAPSHOT_SCRIPT: &str = r#"(() => {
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

/// The page script for an action that addresses no element (keypress, window scroll, typing
/// into the focused element). Element actions go through `observe.js` by ref instead.
pub(crate) fn automation_script(action: &BrowserAutomationAction) -> Result<String, BrowserError> {
    match action {
        BrowserAutomationAction::Keypress { key } => {
            let parsed = parse_keypress(key)?;
            let key = serde_json::to_string(&parsed.key)
                .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
            let meta_key = parsed.meta_key;
            let ctrl_key = parsed.ctrl_key;
            let alt_key = parsed.alt_key;
            let shift_key = parsed.shift_key;
            Ok(format!(
                "(() => {{ const target = document.activeElement || document.body || document.documentElement; const init = {{ bubbles: true, cancelable: true, key: {key}, metaKey: {meta_key}, ctrlKey: {ctrl_key}, altKey: {alt_key}, shiftKey: {shift_key} }}; const keydown = new KeyboardEvent('keydown', init); const notPrevented = target ? target.dispatchEvent(keydown) : true; const keyup = new KeyboardEvent('keyup', init); if (target) {{ target.dispatchEvent(keyup); }} if (!notPrevented) {{ throw new Error('keydown prevented'); }} return 'ok'; }})()"
            ))
        }
        BrowserAutomationAction::Scroll {
            reference: None,
            x,
            y,
        } => {
            let dx = x.unwrap_or(0);
            let dy = y.unwrap_or(0);
            Ok(format!(
                "(() => {{ window.scrollBy({{ left: {dx}, top: {dy}, behavior: 'instant' }}); return 'ok'; }})()"
            ))
        }
        BrowserAutomationAction::Type {
            reference: None,
            text,
        } => {
            let text_json = serde_json::to_string(text)
                .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
            Ok(format!(
                "(() => {{ const element = document.activeElement || document.body; if (!element) throw new Error('element disappeared'); if (element.matches('input[type=\"password\"]')) return JSON.stringify({{ok:false,code:'BROWSER_CREDENTIAL_BLOCKED',message:'password fields require `ferryx browser vault`'}}); element.focus(); const str = {text_json}; for (const ch of str) {{ const init = {{ bubbles: true, cancelable: true, key: ch }}; element.dispatchEvent(new KeyboardEvent('keydown', init)); element.dispatchEvent(new KeyboardEvent('keypress', init)); if (element.value !== undefined) {{ element.value = (element.value || '') + ch; element.dispatchEvent(new Event('input', {{ bubbles: true }})); }} else if (element.isContentEditable) {{ document.execCommand('insertText', false, ch); }} element.dispatchEvent(new KeyboardEvent('keyup', init)); }} if (element.value !== undefined) {{ element.dispatchEvent(new Event('change', {{ bubbles: true }})); }} return JSON.stringify({{ok:true}}); }})()"
            ))
        }
        _ => Err(BrowserError::AutomationFailed(
            "element actions are addressed by ref".into(),
        )),
    }
}

#[cfg(test)]
mod automation_tests {
    use super::*;

    #[test]
    fn automation_snapshot_never_reads_field_values_and_names_password_fields_by_label() {
        assert!(AUTOMATION_SNAPSHOT_SCRIPT.contains("element.type === 'password'"));
        assert!(!AUTOMATION_SNAPSHOT_SCRIPT.contains(".value"));
    }

    #[test]
    fn untargeted_actions_encode_text_as_json_and_element_actions_need_a_ref() {
        let typed = automation_script(&BrowserAutomationAction::Type {
            reference: None,
            text: "hello'); window.bad = true; //".into(),
        })
        .expect("type into the focused element");
        assert!(typed.contains("const str = \"hello'); window.bad = true; //\""));
        let scroll = automation_script(&BrowserAutomationAction::Scroll {
            reference: None,
            x: Some(0),
            y: Some(200),
        })
        .expect("window scroll");
        assert!(scroll.contains("window.scrollBy({ left: 0, top: 200"));
        let error = automation_script(&BrowserAutomationAction::Click {
            reference: "d1.1".into(),
        })
        .expect_err("element actions go through observe.js");
        assert_eq!(
            error,
            BrowserError::AutomationFailed("element actions are addressed by ref".into())
        );
    }

    #[test]
    fn untargeted_type_refuses_a_focused_password_field_in_band() {
        let typed = || BrowserAutomationRequest {
            postcondition: None,
            browser_id: "b1".into(),
            generation: 1,
            action: BrowserAutomationAction::Type {
                reference: None,
                text: "pw".into(),
            },
        };
        let script = automation_script(&typed().action).expect("type into the focused element");
        // The page refuses before it touches value or input events.
        assert!(script.contains(r#"element.matches('input[type="password"]')"#));
        assert!(script.contains("BROWSER_CREDENTIAL_BLOCKED"));
        // The dispatcher reads that refusal back instead of discarding it, so a blocked
        // password field never reports a successful keystroke.
        let error = parse_type_refusal(
            &typed(),
            r#"{"ok":false,"code":"BROWSER_CREDENTIAL_BLOCKED"}"#,
        )
        .expect_err("a password refusal is not a successful act");
        assert_eq!(
            crate::ipc::error::IpcError::from(error).code.to_string(),
            "BROWSER_CREDENTIAL_BLOCKED"
        );
        // The same page result on an action that only moves focus reads nothing, so it stands.
        let mut click = typed();
        click.action = BrowserAutomationAction::Focus {
            reference: "d1.1".into(),
        };
        assert!(parse_type_refusal(&click, r#"{"ok":true}"#).is_ok());
    }

    #[test]
    fn parse_keypress_valid_combinations() {
        assert_eq!(
            parse_keypress("Meta+ArrowLeft").unwrap(),
            ParsedKeypress {
                key: "ArrowLeft".into(),
                meta_key: true,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Control+Shift+ArrowRight").unwrap(),
            ParsedKeypress {
                key: "ArrowRight".into(),
                meta_key: false,
                ctrl_key: true,
                alt_key: false,
                shift_key: true,
            }
        );
        assert_eq!(
            parse_keypress("Ctrl+Shift+ArrowRight").unwrap(),
            ParsedKeypress {
                key: "ArrowRight".into(),
                meta_key: false,
                ctrl_key: true,
                alt_key: false,
                shift_key: true,
            }
        );
        assert_eq!(
            parse_keypress("Alt+Backspace").unwrap(),
            ParsedKeypress {
                key: "Backspace".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: true,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Meta+Delete").unwrap(),
            ParsedKeypress {
                key: "Delete".into(),
                meta_key: true,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Shift+Home").unwrap(),
            ParsedKeypress {
                key: "Home".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: true,
            }
        );
        assert_eq!(
            parse_keypress("End").unwrap(),
            ParsedKeypress {
                key: "End".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("PageUp").unwrap(),
            ParsedKeypress {
                key: "PageUp".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("PageDown").unwrap(),
            ParsedKeypress {
                key: "PageDown".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Enter").unwrap(),
            ParsedKeypress {
                key: "Enter".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Escape").unwrap(),
            ParsedKeypress {
                key: "Escape".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Tab").unwrap(),
            ParsedKeypress {
                key: "Tab".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("ArrowUp").unwrap(),
            ParsedKeypress {
                key: "ArrowUp".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("ArrowDown").unwrap(),
            ParsedKeypress {
                key: "ArrowDown".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("a").unwrap(),
            ParsedKeypress {
                key: "a".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("ñ").unwrap(),
            ParsedKeypress {
                key: "ñ".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("+").unwrap(),
            ParsedKeypress {
                key: "+".into(),
                meta_key: false,
                ctrl_key: false,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Ctrl++").unwrap(),
            ParsedKeypress {
                key: "+".into(),
                meta_key: false,
                ctrl_key: true,
                alt_key: false,
                shift_key: false,
            }
        );
        assert_eq!(
            parse_keypress("Meta+Alt+Control+Shift+Tab").unwrap(),
            ParsedKeypress {
                key: "Tab".into(),
                meta_key: true,
                ctrl_key: true,
                alt_key: true,
                shift_key: true,
            }
        );
    }

    #[test]
    fn keypress_script_encodes_modifiers_and_events() {
        let cases = [
            (
                "Meta+ArrowLeft",
                "\"ArrowLeft\"",
                "metaKey: true",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
            (
                "Control+Shift+ArrowRight",
                "\"ArrowRight\"",
                "metaKey: false",
                "ctrlKey: true",
                "altKey: false",
                "shiftKey: true",
            ),
            (
                "Ctrl+Shift+ArrowRight",
                "\"ArrowRight\"",
                "metaKey: false",
                "ctrlKey: true",
                "altKey: false",
                "shiftKey: true",
            ),
            (
                "Alt+Backspace",
                "\"Backspace\"",
                "metaKey: false",
                "ctrlKey: false",
                "altKey: true",
                "shiftKey: false",
            ),
            (
                "Meta+Delete",
                "\"Delete\"",
                "metaKey: true",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
            (
                "a",
                "\"a\"",
                "metaKey: false",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
            (
                "ñ",
                "\"ñ\"",
                "metaKey: false",
                "ctrlKey: false",
                "altKey: false",
                "shiftKey: false",
            ),
        ];

        for (input, expected_key, expected_meta, expected_ctrl, expected_alt, expected_shift) in
            cases
        {
            let script = automation_script(&BrowserAutomationAction::Keypress {
                key: input.to_string(),
            })
            .unwrap_or_else(|err| panic!("failed to build script for '{input}': {err:?}"));

            assert!(
                script.contains(&format!("key: {expected_key}")),
                "script for '{input}' should contain key: {expected_key}, got: {script}"
            );
            assert!(
                script.contains(expected_meta),
                "script for '{input}' should contain {expected_meta}, got: {script}"
            );
            assert!(
                script.contains(expected_ctrl),
                "script for '{input}' should contain {expected_ctrl}, got: {script}"
            );
            assert!(
                script.contains(expected_alt),
                "script for '{input}' should contain {expected_alt}, got: {script}"
            );
            assert!(
                script.contains(expected_shift),
                "script for '{input}' should contain {expected_shift}, got: {script}"
            );
            assert!(
                script.contains("bubbles: true"),
                "script for '{input}' should contain bubbles: true"
            );
            assert!(
                script.contains("cancelable: true"),
                "script for '{input}' should contain cancelable: true"
            );
            assert!(
                script.contains("'keydown'"),
                "script for '{input}' should dispatch keydown"
            );
            assert!(
                script.contains("'keyup'"),
                "script for '{input}' should dispatch keyup"
            );
            assert!(
                script.contains("throw new Error(") || script.contains("throw new Error"),
                "script for '{input}' should throw error if keydown was prevented"
            );
        }
    }

    #[test]
    fn keypress_script_rejects_invalid_inputs() {
        let invalid_cases = [
            "",
            "Meta",
            "Ctrl",
            "Control",
            "Alt",
            "Shift",
            "Ctrl+Shift",
            "Meta+Alt",
            "ArrowLeft+ArrowRight",
            "a+b",
            "Ctrl+a+b",
            "Enter+Tab",
            "Ctrl+",
            "+a",
            "++",
            "Ctrl+++",
            "Command+ArrowLeft",
            "Super+a",
            "F1",
            "Ctrl+Ctrl+a",
        ];

        for input in invalid_cases {
            let res = automation_script(&BrowserAutomationAction::Keypress {
                key: input.to_string(),
            });
            assert!(
                res.is_err(),
                "keypress input '{input}' should fail validation, but succeeded with: {:?}",
                res.ok()
            );
        }
    }
}

pub(crate) async fn eval_webview<R: tauri::Runtime>(
    webview: tauri::Webview<R>,
    script: String,
) -> Result<String, BrowserError> {
    // wry drops the callback of an eval queued before the first commit (`webview_ready`).
    crate::browser::webview_ready::wait(
        webview.label(),
        crate::browser::bridge::EVAL_READY_TIMEOUT,
    )
    .await;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    let sender = Arc::new(std::sync::Mutex::new(Some(sender)));
    webview
        .eval_with_callback(script, move |result| {
            if let Some(sender) = sender.lock().ok().and_then(|mut slot| slot.take()) {
                let _ = sender.send(result);
            }
        })
        .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
    let label = webview.label().to_string();
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .map_err(|_| webview_timed_out(&label))?
        .map_err(|_| BrowserError::AutomationFailed("webview evaluation was cancelled".into()))
}

pub const BROWSER_STATE_CHANGED_EVENT: &str = "browser_state_changed";

fn emit_browser_state<R: tauri::Runtime>(webview: &tauri::Webview<R>, state: &BrowserState) {
    crate::ipc::browser_library::observe_browser_state(webview.app_handle(), state);
    let _ = webview.app_handle().emit(
        BROWSER_STATE_CHANGED_EVENT,
        BrowserStateChangedPayload::from(state),
    );
}

/// Publishes state changes the manager makes outside a webview callback as
/// `browser_state_changed`. The trusted bridge kind is one: Windows upgrades it from a CDP
/// completion that has no webview in scope, and the toolbar's pick capability depends on it.
pub fn install_browser_state_emitter<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
) {
    let app = app.clone();
    manager.set_state_listener(Arc::new(move |state: &BrowserState| {
        crate::ipc::browser_library::observe_browser_state(&app, state);
        let _ = app.emit(
            BROWSER_STATE_CHANGED_EVENT,
            BrowserStateChangedPayload::from(state),
        );
    }));
}

fn update_webview_state<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    manager: Arc<BrowserManager>,
    browser_id: String,
    url: Option<String>,
    title: Option<String>,
    loading: Option<bool>,
    error: Option<String>,
) {
    if let Ok(state) =
        manager.update_navigation_state(&browser_id, url, title, loading, None, None, error)
    {
        emit_browser_state(webview, &state);
    }

    #[cfg(target_os = "macos")]
    {
        let manager = Arc::clone(&manager);
        let browser_id = browser_id.clone();
        let webview_for_emit = webview.clone();
        // A finished load also re-reads the document title: the title observer can miss the
        // change on a same-tab navigation, which left the previous page's title on the tab.
        let load_finished = loading == Some(false);
        let _ = webview.with_webview(move |platform_webview| unsafe {
            let native: &objc2_web_kit::WKWebView = &*platform_webview.inner().cast();
            let title = load_finished
                .then(|| native.title().map(|title| title.to_string()))
                .flatten()
                .filter(|title| !title.trim().is_empty());
            if let Ok(state) = manager.update_navigation_state(
                &browser_id,
                None,
                title,
                None,
                Some(native.canGoBack()),
                Some(native.canGoForward()),
                None,
            ) {
                emit_browser_state(&webview_for_emit, &state);
            }
        });
    }
}

/// Decides whether a freshly created browser child webview should be kept or
/// discarded. `session_exists` reflects whether the manager still holds the
/// browser session: when the async side of `cmd_browser_create` gives up
/// (timeout or dispatch failure) it removes the session and reports an error,
/// but the queued main-thread closure still runs afterwards — in that case it
/// must close the webview instead of leaving it shown and unmanageable.
fn keep_or_discard_fresh_webview(session_exists: bool) -> Result<(), String> {
    if session_exists {
        Ok(())
    } else {
        Err(
            "browser webview was created after its session was abandoned; closing the orphaned webview"
                .to_string(),
        )
    }
}

/// Whether a new tab's webview takes keyboard focus as it is created. WebView2 creation moves
/// focus with `ICoreWebView2Controller::MoveFocus`, which fails with E_INVALIDARG while the
/// host window is minimized and aborts the whole creation, so a minimized host gets an
/// unfocused webview (the user focuses the page when they restore the window).
fn focus_new_webview(host_minimized: bool) -> bool {
    !host_minimized
}

/// Tauri's `add_child` hands back a handle even when the engine failed to create the webview
/// (tauri-runtime-wry only logs the error), and that tab would stay dead for good. On the main
/// thread a bounds query for a webview that does not exist fails at once, so `probe` (the
/// fresh handle's `bounds()`) tells a created webview from a dead handle.
fn check_created_webview<T, E: std::fmt::Display>(probe: Result<T, E>) -> Result<(), String> {
    probe
        .map(|_| ())
        .map_err(|error| format!("the browser engine did not create the tab's webview ({error})"))
}

static CREATED_SESSION_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Re-checks the session once the platform bridge is installed. The 5 s creation timeout
/// can remove the session after the orphan check passed but before the install finished;
/// then `discard` must close the webview and forget the bridge state installed for it.
fn discard_if_abandoned_after_install(
    session_exists: impl FnOnce() -> bool,
    discard: impl FnOnce(),
) -> Result<(), String> {
    if session_exists() {
        return Ok(());
    }
    discard();
    Err("browser session was abandoned while its trusted bridge was installed; closing the orphaned webview".to_string())
}

/// Passes `result` through and, when it is an error, drops the session that was
/// already registered so neither the manager nor CREATED_SESSION_IDS keeps it.
#[cfg(any(not(target_os = "macos"), test))]
fn discard_session_on_error<T, E>(
    manager: &BrowserManager,
    browser_id: &str,
    result: Result<T, E>,
) -> Result<T, E> {
    if result.is_err() {
        discard_failed_session(manager, browser_id);
    }
    result
}

/// Drops a session whose webview creation failed.
fn discard_failed_session(manager: &BrowserManager, browser_id: &str) {
    manager.remove_session(browser_id);
    CREATED_SESSION_IDS.lock().retain(|id| id != browser_id);
}

/// Drops a session whose webview creation failed once the main-thread creation step was
/// queued, which may already have installed the platform bridge for its webview label.
fn discard_failed_creation<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) {
    discard_failed_creation_with(manager, browser_id, |label| {
        crate::browser::bridge::forget_webview(app, label)
    });
}

fn discard_failed_creation_with(
    manager: &BrowserManager,
    browser_id: &str,
    forget_bridge: impl FnOnce(&str),
) {
    if let Ok(state) = manager.get_state(browser_id) {
        forget_bridge(&state.webview_label);
    }
    discard_failed_session(manager, browser_id);
}

/// Queues a main-thread close of the webview of a session whose main-thread creation
/// step did not report back in time, then drops the session.
///
/// Ordering: the creation closure and this close are both `run_on_main_thread` tasks
/// on the one event-loop proxy (`send_user_message(Message::Task)` in tauri-runtime-wry),
/// which runs tasks in FIFO order. The close is queued after the timeout fired, so after
/// the creation closure was queued, and runs only once that closure has finished:
/// - If the closure was still pending or running, it may have passed its re-check and
///   navigated, attached (Linux overlay) and shown the child; the close then removes the
///   child and its overlay entry.
/// - If the closure had already closed the child itself or never created it,
///   `get_webview` misses and `detach_child` finds nothing, so the close is a no-op.
///
/// The close is queued before the session is dropped. The Linux overlay entry is keyed
/// by `browser_id`, which a caller may supply, and a create reusing it is refused while
/// this session still exists. So any later create with the same id queues its own
/// creation closure after this close, and the close cannot detach that new session's
/// overlay entry.
/// Neither step holds a lock while the other runs: queueing takes no lock, and
/// `discard` takes and releases its own locks.
fn discard_timed_out_creation_with(
    webview_label: &str,
    browser_id: &str,
    discard: impl FnOnce(),
    queue_main_thread_close: impl FnOnce(String, String),
) {
    queue_main_thread_close(webview_label.to_string(), browser_id.to_string());
    discard();
}

fn discard_timed_out_creation<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    state: &BrowserState,
) {
    discard_timed_out_creation_with(
        &state.webview_label,
        &state.browser_id,
        || discard_failed_creation(app, manager, &state.browser_id),
        |webview_label, browser_id| {
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                close_abandoned_webview(&handle, &webview_label, &browser_id);
            });
        },
    );
}

/// Main thread only. Closes a webview whose session is already gone and releases its
/// Linux overlay entry and Windows bridge world; each step is a no-op when nothing is
/// left. The Windows world can outlive `remove_session` when a stale creation closure
/// installs it after the session was dropped.
fn close_abandoned_webview<R: tauri::Runtime>(
    app: &AppHandle<R>,
    webview_label: &str,
    browser_id: &str,
) {
    #[cfg(target_os = "linux")]
    {
        let _ = crate::browser::linux::implementation::detach_child(browser_id);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = browser_id;
    #[cfg(target_os = "windows")]
    crate::browser::bridge::windows::forget_webview(webview_label);
    if let Some(webview) = app.get_webview(webview_label) {
        let _ = webview.close();
    }
}

pub fn record_session_created(browser_id: &str) {
    let mut ids = CREATED_SESSION_IDS.lock();
    ids.retain(|id| id != browser_id);
    ids.push(browser_id.to_string());
}

pub fn identify_browser_session(manager: &BrowserManager) -> Option<BrowserSessionSummary> {
    let visible_sessions: Vec<BrowserSessionSummary> = manager
        .list_sessions()
        .into_iter()
        .filter(|s| s.visible)
        .collect();

    if visible_sessions.is_empty() {
        return None;
    }

    if visible_sessions.len() == 1 {
        return visible_sessions.into_iter().next();
    }

    let ids = CREATED_SESSION_IDS.lock();
    visible_sessions
        .into_iter()
        .max_by_key(|s| ids.iter().rposition(|id| id == &s.browser_id))
}

/// WebView2 runtime `101.0.1210.39` is the oldest one that honors `incognito`;
/// older runtimes ignore the flag and keep cookies and history for what the UI
/// calls a private profile.
#[cfg(any(target_os = "windows", test))]
const WEBVIEW2_PRIVATE_PROFILE_MINIMUM: (u32, u32, u32, u32) = (101, 0, 1210, 39);

/// Whether a WebView2 runtime version string predates the version that honors
/// `incognito`. Unparseable strings count as too old, so the caller warns
/// rather than staying silent.
#[cfg(any(target_os = "windows", test))]
fn webview2_version_is_below_private_profile_minimum(version: &str) -> bool {
    let mut parts = version
        .trim()
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let parsed = (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    );
    parsed < WEBVIEW2_PRIVATE_PROFILE_MINIMUM
}

pub async fn create_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: CreateBrowserRequest,
) -> Result<BrowserState, IpcError> {
    create_browser_session_with_opener(app, manager, request, None).await
}

/// Creates a browser session, optionally as the popup of an existing tab.
///
/// `opener` carries the link the popup-open action reported: the tab that called
/// `window.open` and the opener page's own popup id. With it, the tab's bridge script
/// installs the opener proxy and the popup -> opener link is registered, which is what
/// lets the OAuth callback travel back through the host instead of a BroadcastChannel
/// that only ever reached the same origin and storage partition.
pub async fn create_browser_session_with_opener<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: CreateBrowserRequest,
    opener: Option<crate::browser::BrowserOpenerLink>,
) -> Result<BrowserState, IpcError> {
    create_browser_session_in_window(app, manager, request, opener, None).await
}

/// Whether a tab being created is some tab's popup, which gives its page a `window.opener`.
/// A native new-window tab arrives with the id the host already linked to its opener
/// (handle_native_new_window): it is a popup too, though the UI passed no opener link.
fn creation_is_popup(
    request: &CreateBrowserRequest,
    opener: Option<&crate::browser::BrowserOpenerLink>,
) -> bool {
    opener.is_some()
        || request
            .browser_id
            .as_deref()
            .is_some_and(|id| crate::browser::popup::lookup(id).is_some())
}

/// Creates a browser session whose webview mounts in `host_window`: the calling window for UI
/// commands. Without one (CLI, remote and other background callers) it mounts in the focused app
/// window, which is `main` while only one window exists.
pub async fn create_browser_session_in_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: CreateBrowserRequest,
    opener: Option<crate::browser::BrowserOpenerLink>,
    host_window: Option<tauri::Window<R>>,
) -> Result<BrowserState, IpcError> {
    if let Some(restored_browser_id) = request.browser_id.as_deref() {
        if let Ok(existing) = manager.get_state(restored_browser_id) {
            record_session_created(&existing.browser_id);
            if let Some(link) = opener.as_ref() {
                if !crate::browser::popup::link(
                    &existing.browser_id,
                    &link.browser_id,
                    &link.handle,
                ) {
                    let _ = close_browser_session(app, manager, &existing.browser_id, None).await;
                    return Err(BrowserError::CreateFailed(
                        "popup closed while creation pending".into(),
                    )
                    .into());
                }
            }
            return Ok(existing);
        }
    }
    // A native new-window tab whose page handle closed before this create arrived (see
    // trusted_bridge_sink): refuse it rather than land a tab the page already closed.
    if request
        .browser_id
        .as_deref()
        .is_some_and(|id| manager.take_closed_before_create(id))
    {
        return Err(
            BrowserError::CreateFailed("popup closed while creation pending".into()).into(),
        );
    }

    let is_popup = creation_is_popup(&request, opener.as_ref());

    // UI commands mount the tab in their calling window; background callers (CLI, remote) in
    // the focused app window.
    let host_window = host_window
        .filter(|window| crate::window_registry::is_app_window_label(window.label()))
        .or_else(|| crate::window_registry::focused_window(app));

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let cef_engine_dir = match create_engine(app, &request, is_popup).await? {
        crate::browser::BrowserEngine::Chromium => default_engine_dir(app).await,
        crate::browser::BrowserEngine::System => None,
    };
    // An X11 window hosts the engine's windows; a native Wayland window shows its tabs painted
    // off screen. A Wayland compositor without what that needs keeps tabs on the system
    // webview: Settings > Browser says why, and so does the pane once it is registered.
    #[cfg(target_os = "linux")]
    let has_engine_parent = host_window
        .as_ref()
        .is_some_and(|window| crate::browser::cef_engine::engine_parent(window).is_ok());
    #[cfg(target_os = "linux")]
    let wayland_notice = wayland_engine_notice(cef_engine_dir.is_some(), has_engine_parent);
    #[cfg(target_os = "linux")]
    let cef_engine_dir = cef_engine_dir.filter(|_| has_engine_parent);
    // The Chromium engine keeps a named profile in its own directory; WebKit cannot.
    #[cfg(target_os = "macos")]
    if cef_engine_dir.is_none()
        && request
            .profile
            .as_ref()
            .is_some_and(BrowserProfileId::is_named)
    {
        return Err(BrowserError::UnsupportedProfile(
            "named persistent browser profiles are unavailable on macOS WebKit".into(),
        )
        .into());
    }
    let state = manager.register_session(request.clone())?;
    record_session_created(&state.browser_id);
    // Without this the tab would quietly open on the system webview, leaving the user to guess
    // why the Chromium engine they installed is not used.
    #[cfg(target_os = "linux")]
    if let Some(message) = wayland_notice {
        let notice = crate::browser::engine_install::record_fallback(&state.browser_id, message);
        let _ = app.emit(
            crate::ipc::browser_engine::BROWSER_ENGINE_FALLBACK_EVENT,
            notice,
        );
    }

    #[cfg(target_os = "windows")]
    let autoplay_gated = crate::browser::gestures::system_autoplay_gated(
        request
            .profile
            .as_ref()
            .unwrap_or(&BrowserProfileId::Default),
    )
    .is_ok();
    #[cfg(not(target_os = "macos"))]
    let profile_data_dir = match request.profile.as_ref() {
        Some(BrowserProfileId::Named(profile_id)) => {
            let root = discard_session_on_error(
                manager,
                &state.browser_id,
                crate::browser::data_paths::app_data_root(app).map_err(BrowserError::CreateFailed),
            )?;
            let data_dir = crate::browser::data_paths::named_profile_dir(&root, profile_id);
            discard_session_on_error(
                manager,
                &state.browser_id,
                tokio::fs::create_dir_all(&data_dir)
                    .await
                    .map_err(|error| BrowserError::CreateFailed(error.to_string())),
            )?;
            Some(data_dir)
        }
        // InPrivate keeps no site data, so a private tab loses nothing by leaving the app's
        // folder, and its own WebView2 environment can gate autoplay.
        #[cfg(target_os = "windows")]
        Some(BrowserProfileId::Private) => {
            let root = discard_session_on_error(
                manager,
                &state.browser_id,
                crate::browser::data_paths::app_data_root(app).map_err(BrowserError::CreateFailed),
            )?;
            let data_dir = crate::browser::data_paths::private_webview_dir(&root);
            discard_session_on_error(
                manager,
                &state.browser_id,
                tokio::fs::create_dir_all(&data_dir)
                    .await
                    .map_err(|error| BrowserError::CreateFailed(error.to_string())),
            )?;
            Some(data_dir)
        }
        // The default profile (and the private one off Windows) shares the app webview's folder,
        // which an isolated run moves under FERRYX_DATA_DIR (WebView2 would otherwise use
        // %LOCALAPPDATA%).
        _ => crate::browser::data_paths::shared_webview_dir(
            std::env::var_os("FERRYX_DATA_DIR").as_deref(),
        ),
    };
    // WebKit has no data folder; an isolated run gets its own website data store instead.
    #[cfg(target_os = "macos")]
    let isolated_store = crate::browser::data_paths::shared_webview_dir(
        std::env::var_os("FERRYX_DATA_DIR").as_deref(),
    )
    .map(|dir| crate::browser::data_paths::data_store_identifier(&dir));

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let state = match cef_engine_dir {
        Some(engine_dir) => {
            let browser_id = state.browser_id.clone();
            match create_cef_browser_session(
                app,
                manager,
                state,
                engine_dir,
                None,
                host_window.clone(),
            )
            .await
            {
                Ok(state) => return Ok(state),
                // The engine could not open the tab: it opens on the system webview instead,
                // and its pane says why.
                Err(error) => crate::ipc::browser_engine::fall_back_to_system_webview(
                    app,
                    manager,
                    &request,
                    &browser_id,
                    error,
                )?,
            }
        }
        None => state,
    };

    if let Some(host_window) = host_window {
        let label = state.webview_label.clone();
        let target_url = state.url.clone();
        let bounds = request.bounds.clone();
        let visible = state.visible;
        let browser_id = state.browser_id.clone();
        let incognito = state.profile_id.is_private();
        let zoom_factor = state.zoom_factor;
        let bridge_app = app.clone();
        let bridge_browser_id = browser_id.clone();
        let page_manager = Arc::clone(manager);
        let title_manager = Arc::clone(manager);
        let creation_manager = Arc::clone(manager);
        let bridge_manager = Arc::clone(manager);
        let new_window_manager = Arc::clone(manager);
        let new_window_app = app.clone();
        let new_window_browser_id = browser_id.clone();
        let page_browser_id = browser_id.clone();
        let title_browser_id = browser_id.clone();
        let download_browser_id = browser_id.clone();

        let guest_bridge_nonce = uuid::Uuid::new_v4().to_string();
        let nonce = guest_bridge_nonce.clone();
        let eval_bridge_script = browser_guest_bridge_script(&guest_bridge_nonce, is_popup);
        let page_load_bridge_script = eval_bridge_script.clone();
        // The guest starts at about:blank so the platform bridge install (which only takes
        // effect from the next document on WebKit) is in place before the first real page.
        // Until the target navigation starts, the bootstrap about:blank load events are
        // not a load failure of the target URL, so they are ignored.
        let bootstrapping_blank = Arc::new(std::sync::atomic::AtomicBool::new(
            target_url != "about:blank",
        ));
        let page_bootstrapping_blank = Arc::clone(&bootstrapping_blank);
        let install_ctx = crate::browser::bridge::BridgeInstallCtx {
            browser_id: browser_id.clone(),
            manager: Arc::clone(manager),
            sink: trusted_bridge_sink(app.clone(), Arc::clone(manager)),
        };
        let (creation_sender, creation_receiver) =
            tokio::sync::oneshot::channel::<Result<(), String>>();
        crate::browser::webview_ready::expect(&label);

        // Tauri documents that `incognito` needs the WebView2 runtime
        // 101.0.1210.39 or newer on Windows and silently does nothing on older
        // runtimes, so a "Private" tab would still keep cookies and history.
        // Warn instead of letting the profile lie; the profile selection itself
        // is unchanged.
        #[cfg(target_os = "windows")]
        if incognito {
            match tauri::webview_version() {
                Ok(version) => {
                    if webview2_version_is_below_private_profile_minimum(&version) {
                        let _ = manager.set_private_profile_degraded(&state.browser_id, true);
                        tracing::warn!(
                            version = %version,
                            "WebView2 runtime is older than 101.0.1210.39; the private browser profile will keep cookies and history"
                        );
                    }
                }
                Err(error) => {
                    let _ = manager.set_private_profile_degraded(&state.browser_id, true);
                    tracing::warn!(
                        %error,
                        "could not read the WebView2 runtime version; the private browser profile may keep cookies and history"
                    )
                }
            }
        }

        let window_clone = host_window.clone();
        let run_result = host_window.run_on_main_thread(move || {
            let host_minimized = window_clone.is_minimized().unwrap_or(false);
            let target_parsed: Option<tauri::Url> = target_url.parse().ok();
            let parsed_url: tauri::WebviewUrl = match "about:blank".parse() {
                Ok(blank) => tauri::WebviewUrl::External(blank),
                Err(_) => tauri::WebviewUrl::App("about:blank".into()),
            };

            let focused_on_create = focus_new_webview(host_minimized);
            if focused_on_create {
                new_window_manager.begin_programmatic_page_focus_for(
                    Some(window_clone.label()),
                    &new_window_browser_id,
                    std::time::Duration::from_millis(500),
                    false,
                );
            }
            let builder = tauri::WebviewBuilder::new(label, parsed_url)
                // OS file drops go to the page (drop zones, <input type=file>), not to Tauri's DragDrop event.
                .disable_drag_drop_handler()
                .focused(focused_on_create)
                .user_agent(crate::browser::default_desktop_user_agent())
                .incognito(incognito)
                .devtools(true)
                .initialization_script(browser_guest_bridge_script(&guest_bridge_nonce, is_popup))
                // Native downloads (WKDownload / WebView2 / WebKitDownload) feed the shelf.
                .on_download(crate::ipc::browser_system::webview_download_handler(download_browser_id))
                // Native new windows never open. In an Isolated tab the broker owns
                // window.open; in an Unavailable tab nothing can attest the request, so it is
                // denied visibly instead of vanishing (design 3.5, "as implemented").
                .on_new_window(move |url, _features| {
                    handle_native_new_window(&new_window_app, &new_window_manager, &new_window_browser_id, &url);
                    tauri::webview::NewWindowResponse::Deny
                })
                .on_navigation(
                    move |target| match parse_browser_guest_action(target, &nonce) {
                        // Class (b) only: self-scoped shortcuts and popup-handle traffic.
                        // Class (a) actions arrive through the trusted bridge sink.
                        Some(BrowserGuestAction::Shortcut(action)) => {
                            let _ = bridge_app.emit(
                                BROWSER_SHORTCUT_REQUESTED_EVENT,
                                BrowserShortcutRequestedPayload {
                                    browser_id: bridge_browser_id.clone(),
                                    action,
                                },
                            );
                            false
                        }
                        Some(BrowserGuestAction::PopupNavigate { url, handle }) => {
                            let app = bridge_app.clone();
                            let manager = Arc::clone(&bridge_manager);
                            let opener_browser_id = bridge_browser_id.clone();
                            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                                if let Err(error) = navigate_linked_popup(
                                    &app,
                                    &manager,
                                    &opener_browser_id,
                                    &handle,
                                    &url,
                                )
                                .await
                                {
                                    tracing::warn!(%error, opener = %opener_browser_id, "popup navigation refused");
                                }
                            }));
                            false
                        }
                        Some(BrowserGuestAction::OpenerMessage { message }) => {
                            let app = bridge_app.clone();
                            let manager = Arc::clone(&bridge_manager);
                            let popup_browser_id = bridge_browser_id.clone();
                            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                                deliver_popup_opener_message(
                                    &app,
                                    &manager,
                                    &popup_browser_id,
                                    &message,
                                )
                                .await;
                            }));
                            false
                        }
                        Some(BrowserGuestAction::PopupCloseHandle { handle }) => {
                            let app = bridge_app.clone();
                            let manager = Arc::clone(&bridge_manager);
                            let opener_browser_id = bridge_browser_id.clone();
                            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                                close_linked_popup(&app, &manager, &opener_browser_id, &handle).await;
                            }));
                            false
                        }
                        Some(BrowserGuestAction::PopupMessage { handle, message }) => {
                            let app = bridge_app.clone();
                            let manager = Arc::clone(&bridge_manager);
                            let opener_browser_id = bridge_browser_id.clone();
                            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                                deliver_popup_handle_message(
                                    &app,
                                    &manager,
                                    &opener_browser_id,
                                    &handle,
                                    &message,
                                )
                                .await;
                            }));
                            false
                        }
                        Some(BrowserGuestAction::PageNotification { message }) => {
                            let page_url = bridge_manager
                                .get_state(&bridge_browser_id)
                                .map(|state| state.url)
                                .unwrap_or_default();
                            crate::ipc::browser_system::handle_page_notification(
                                &bridge_app,
                                &bridge_manager,
                                &bridge_browser_id,
                                &page_url,
                                &message,
                            );
                            false
                        }
                        // A page navigating to another app's scheme (mailto:, zoommtg:...) asks first.
                        None if is_external_scheme_target(target.as_str()) => {
                            offer_new_window(
                                &bridge_app,
                                &bridge_manager,
                                &bridge_browser_id,
                                target.as_str(),
                                crate::browser::model::BrowserSchemeKind::External,
                            );
                            false
                        }
                        None => true,
                    },
                )
                .on_page_load(move |webview, payload| {
                    // Any commit, the bootstrap about:blank included, lets wry run evaluations.
                    crate::browser::webview_ready::mark_ready(webview.label());
                    let loading = matches!(payload.event(), PageLoadEvent::Started);
                    let page_url = payload.url().to_string();
                    if page_bootstrapping_blank.load(std::sync::atomic::Ordering::SeqCst) {
                        if page_url == "about:blank" {
                            return;
                        }
                        page_bootstrapping_blank.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    if !loading {
                        let _ = webview.eval(&page_load_bridge_script);
                    } else {
                        // The old document and any dialog it showed are going away.
                        clear_webview_open_dialog(webview.label());
                    }
                    let current_state = page_manager.get_state(&page_browser_id).ok();
                    // A failed load that lands on about:blank keeps the tab's real URL. The
                    // failure itself comes from the native delegates with a typed code (macOS,
                    // WebView2 NavigationCompleted, WebKitGTK load-failed); the generic message
                    // is only for a failure no native source reported.
                    let fallback_to_blank = !cfg!(target_os = "macos")
                        && page_url == "about:blank"
                        && current_state
                            .as_ref()
                            .is_some_and(|state| state.url != "about:blank");
                    let natively_reported = current_state
                        .as_ref()
                        .is_some_and(|state| state.load_error_code.is_some());
                    let error = (!loading && fallback_to_blank && !natively_reported).then(|| {
                        format!(
                            "Failed to load {}",
                            current_state
                                .as_ref()
                                .map_or("page", |state| state.url.as_str())
                        )
                    });
                    let navigation_url = (!fallback_to_blank).then_some(page_url);
                    let loaded_url = navigation_url.clone().filter(|_| !loading);
                    update_webview_state(
                        &webview,
                        Arc::clone(&page_manager),
                        page_browser_id.clone(),
                        navigation_url,
                        None,
                        Some(loading),
                        error,
                    );
                    if let Some(url) = loaded_url {
                        crate::ipc::browser_system::on_webview_page_loaded(
                            webview.app_handle(),
                            &page_manager,
                            &page_browser_id,
                            &url,
                        );
                    }
                })
                .on_document_title_changed(move |webview, title| {
                    update_webview_state(
                        &webview,
                        Arc::clone(&title_manager),
                        title_browser_id.clone(),
                        None,
                        Some(title),
                        None,
                        None,
                    );
                });

            #[cfg(not(target_os = "macos"))]
            let builder = if let Some(data_dir) = profile_data_dir {
                // A named or (Windows) private profile owns its WebView2 environment, so its
                // own browser args cannot clash with the shared one; media there waits for a
                // user gesture.
                #[cfg(target_os = "windows")]
                let builder = if autoplay_gated {
                    builder.additional_browser_args(crate::browser::gestures::WEBVIEW2_AUTOPLAY_ARG)
                } else {
                    builder
                };
                builder.data_directory(data_dir)
            } else {
                builder
            };
            #[cfg(target_os = "macos")]
            let builder = match isolated_store {
                Some(identifier) if !incognito => builder.data_store_identifier(identifier),
                _ => builder,
            };

            let pos = if let Some(ref b) = bounds {
                tauri::LogicalPosition { x: b.x, y: b.y }
            } else {
                tauri::LogicalPosition { x: 0.0, y: 0.0 }
            };

            let size = if let Some(ref b) = bounds {
                tauri::LogicalSize {
                    width: b.width,
                    height: b.height,
                }
            } else {
                tauri::LogicalSize {
                    width: 800.0,
                    height: 600.0,
                }
            };

            #[cfg(target_os = "windows")]
            let host_hwnd = window_clone.hwnd().ok().map(|hwnd| hwnd.0 as isize);
            #[cfg(target_os = "windows")]
            let containers_before = host_hwnd
                .map(crate::browser::webview2_host::containers)
                .unwrap_or_default();
            let creation_outcome = match window_clone.add_child(
                builder,
                tauri::LogicalPosition { x: pos.x, y: pos.y },
                tauri::LogicalSize {
                    width: size.width,
                    height: size.height,
                },
            ) {
                Ok(child) => {
                    match check_created_webview(child.bounds()).and_then(|()| {
                        keep_or_discard_fresh_webview(
                            creation_manager.get_state(&browser_id).is_ok(),
                        )
                    }) {
                        Ok(()) => 'kept: {
                            let _ = child.eval(&eval_bridge_script);
                            let _ = child.set_zoom(zoom_factor);
                            // Camera, microphone and other site permissions ask the user
                            // instead of the engine's default (wry grants media on macOS).
                            crate::browser::site_permissions::install_webview(&child, &browser_id);
                            // Swipe back/forward and pinch zoom like the platform browser.
                            crate::browser::gestures::install(&child, &browser_id);
                            // Dark/light and the under-page colour before the first paint.
                            if let Some(appearance) = creation_manager.appearance() {
                                apply_webview_appearance(&child, &appearance);
                            }
                            // Cancel, Pause and Resume for the downloads this tab's engine runs.
                            crate::browser::webview_download::install(&child);
                            let bridge_kind =
                                crate::browser::bridge::install(&child, &install_ctx);
                            if let Err(error) =
                                creation_manager.set_trusted_bridge(&browser_id, bridge_kind)
                            {
                                tracing::warn!(browser_id = %browser_id, %error, "could not record the trusted bridge kind");
                            }
                            if let Err(message) = discard_if_abandoned_after_install(
                                || creation_manager.get_state(&browser_id).is_ok(),
                                || {
                                    let label = child.label().to_string();
                                    let _ = child.close();
                                    crate::browser::bridge::forget_webview(child.app_handle(), &label);
                                    // remove_session may have run before install inserted the world.
                                    #[cfg(target_os = "windows")]
                                    crate::browser::bridge::windows::forget_webview(&label);
                                },
                            ) {
                                break 'kept Err(message);
                            }
                            match target_parsed.filter(|url| url.as_str() != "about:blank") {
                                Some(url) => {
                                    if let Err(error) = child.navigate(url) {
                                        bootstrapping_blank
                                            .store(false, std::sync::atomic::Ordering::SeqCst);
                                        tracing::warn!(browser_id = %browser_id, %error, "initial navigation after the bridge install failed");
                                        let _ = creation_manager.update_navigation_state(
                                            &browser_id,
                                            None,
                                            None,
                                            Some(false),
                                            None,
                                            None,
                                            Some(error.to_string()),
                                        );
                                    }
                                }
                                None => {
                                    bootstrapping_blank
                                        .store(false, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            #[cfg(target_os = "linux")]
                            let initial_bounds = creation_manager
                                .get_bounds(&browser_id)
                                .ok()
                                .flatten()
                                .unwrap_or(LogicalRect {
                                    x: pos.x,
                                    y: pos.y,
                                    width: size.width,
                                    height: size.height,
                                });

                            #[cfg(target_os = "linux")]
                            {
                                if let Err(e) = crate::browser::linux::implementation::attach_child_to_overlay(
                                    &window_clone,
                                    &browser_id,
                                    &child,
                                    &initial_bounds,
                                ) {
                                    tracing::warn!(browser_id = %browser_id, error = %e, "Failed to attach child webview to Linux GTK overlay");
                                }
                            }

                            if let Ok(Some(current_bounds)) =
                                creation_manager.get_bounds(&browser_id)
                            {
                                let _ = child.set_bounds(tauri::Rect {
                                    position: tauri::Position::Logical(tauri::LogicalPosition {
                                        x: current_bounds.x,
                                        y: current_bounds.y,
                                    }),
                                    size: tauri::Size::Logical(tauri::LogicalSize {
                                        width: current_bounds.width,
                                        height: current_bounds.height,
                                    }),
                                });
                            }
                            let is_visible =
                                creation_manager.is_visible(&browser_id).unwrap_or(visible);
                            if !is_visible {
                                let _ = child.hide();
                                #[cfg(target_os = "linux")]
                                {
                                    let _ = crate::browser::linux::implementation::set_child_visible(
                                        &browser_id,
                                        false,
                                    );
                                }
                            } else {
                                let _ = child.show();
                                #[cfg(target_os = "linux")]
                                {
                                    let _ = crate::browser::linux::implementation::set_child_visible(
                                        &browser_id,
                                        true,
                                    );
                                }
                            }
                            Ok(())
                        }
                        Err(message) => {
                            // The engine failed to create the webview, or the async side
                            // already gave up and removed the session; never leave a shown
                            // webview behind.
                            let _ = child.close();
                            Err(message)
                        }
                    }
                }
                Err(error) => Err(error.to_string()),
            };
            // A failed WebView2 create keeps the empty window wry made for it over the app.
            #[cfg(target_os = "windows")]
            if let (Err(_), Some(parent)) = (&creation_outcome, host_hwnd) {
                let destroyed = crate::browser::webview2_host::destroy_leaked_containers(
                    parent,
                    &containers_before,
                );
                if destroyed > 0 {
                    tracing::warn!(browser_id = %browser_id, destroyed, "destroyed the empty webview windows of a failed create");
                }
            }
            let _ = creation_sender.send(creation_outcome);
        });

        match run_result {
            Ok(()) => {
                let creation_result =
                    tokio::time::timeout(std::time::Duration::from_secs(5), creation_receiver)
                        .await;
                match creation_result {
                    Ok(Ok(Ok(()))) => {}
                    Ok(Ok(Err(error))) => {
                        discard_failed_creation(app, manager, &state.browser_id);
                        return Err(BrowserError::CreateFailed(error).into());
                    }
                    Ok(Err(_)) | Err(_) => {
                        discard_timed_out_creation(app, manager, &state);
                        return Err(BrowserError::CreateFailed(
                            "browser webview creation did not complete on the main thread".into(),
                        )
                        .into());
                    }
                }
            }
            Err(error) => {
                discard_failed_creation(app, manager, &state.browser_id);
                return Err(BrowserError::CreateFailed(error.to_string()).into());
            }
        }
    } else {
        // No host window to attach to: a session without a webview would be picked as the
        // active tab and fail every later command with WEBVIEW_NOT_FOUND.
        discard_failed_session(manager, &state.browser_id);
        return Err(BrowserError::CreateFailed("no host window available".into()).into());
    }

    if let Some(link) = opener.as_ref() {
        if !crate::browser::popup::link(&state.browser_id, &link.browser_id, &link.handle) {
            let _ = close_browser_session(app, manager, &state.browser_id, None).await;
            return Err(
                BrowserError::CreateFailed("popup closed while creation pending".into()).into(),
            );
        }
    }
    // Report the bridge kind the platform install recorded.
    Ok(manager.get_state(&state.browser_id).unwrap_or(state))
}

/// Publishes a session state change without a webview in scope (CEF tabs have none).
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn emit_session_state<R: tauri::Runtime>(app: &AppHandle<R>, state: &BrowserState) {
    crate::ipc::browser_library::observe_browser_state(app, state);
    let _ = app.emit(
        BROWSER_STATE_CHANGED_EVENT,
        BrowserStateChangedPayload::from(state),
    );
}

/// Opens the tab in its profile's Chromium engine, whose browser window sits over the pane.
/// The engine reports the page's address, title and loading state as events. The tab belongs
/// to `host_window` (the focused app window without one), which the registry records as its
/// owner.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub(crate) async fn create_cef_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    state: BrowserState,
    engine_dir: std::path::PathBuf,
    engine_url: Option<String>,
    host_window: Option<tauri::Window<R>>,
) -> Result<BrowserState, IpcError> {
    let browser_id = state.browser_id.clone();
    // From here until the engine holds the tab, a reload or navigate must not take it for one
    // the engine gave up on and open it a second time.
    let opening = crate::browser::cef_engine::begin_opening(&browser_id);
    // The engine draws its own toolbar, so the pane hides the Ferryx one for this tab.
    let state = match manager.set_engine(&browser_id, crate::browser::BrowserEngine::Chromium) {
        Ok(state) => state,
        Err(error) => {
            discard_failed_session(manager, &browser_id);
            return Err(BrowserError::CreateFailed(error.to_string()).into());
        }
    };
    let url = engine_url.unwrap_or_else(|| state.url.clone());
    if let Err(error) =
        open_cef_tab(app, manager, &state, engine_dir, url.clone(), host_window).await
    {
        discard_failed_session(manager, &browser_id);
        return Err(error);
    }
    if let Some(opening) = opening {
        finish_engine_open(app, manager, &browser_id, opening, &url);
    }
    // A navigation made while the tab opened changed the session after `state` was read.
    let state = manager.get_state(&browser_id).unwrap_or(state);
    emit_session_state(app, &state);
    Ok(state)
}

/// Opens `state`'s tab at `url` in its profile's engine, over the pane's bounds, in
/// `host_window` (the focused app window without one). The session itself is left alone.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn open_cef_tab<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    state: &BrowserState,
    engine_dir: std::path::PathBuf,
    url: String,
    host_window: Option<tauri::Window<R>>,
) -> Result<(), IpcError> {
    use crate::browser::cef_engine;
    let browser_id = state.browser_id.clone();
    let fail = |message: String| -> IpcError { BrowserError::CreateFailed(message).into() };
    let Some(host_window) = host_window
        .filter(|window| crate::window_registry::is_app_window_label(window.label()))
        .or_else(|| crate::window_registry::focused_window(app))
    else {
        return Err(fail("no app window available".into()));
    };
    #[cfg(target_os = "windows")]
    let parent = match host_window.hwnd() {
        Ok(hwnd) => hwnd.0 as isize,
        Err(error) => return Err(fail(format!("app window handle: {error}"))),
    };
    #[cfg(target_os = "macos")]
    let Some(parent) = cef_engine::window_number(&host_window) else {
        return Err(fail("app window number unavailable".into()));
    };
    #[cfg(target_os = "linux")]
    let parent = match cef_engine::engine_parent(&host_window) {
        Ok(parent) => parent,
        Err(reason) => {
            return Err(fail(format!(
                "this Wayland window cannot show Chromium tabs ({})",
                reason.token()
            )));
        }
    };
    let bounds = manager
        .get_bounds(&browser_id)
        .ok()
        .flatten()
        .unwrap_or(LogicalRect {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        });
    let rect = cef_pane_rect(&host_window, &bounds);
    // One engine per profile shares cookies, logins and extensions across that profile's tabs;
    // a private tab's engine keeps its data in memory.
    let profile = state.profile_id.as_str().to_string();
    let cache_dir = if state.profile_id.is_private() {
        None
    } else {
        match resolve_desktop_cef_profile_dir(app, &profile).await {
            Ok(dir) => Some(dir),
            Err(error) => return Err(fail(error.message)),
        }
    };
    if let Some(dir) = cache_dir.as_deref() {
        acquire_desktop_profile_lock(app, &profile, dir).await?;
    }
    let sink = cef_event_sink(app.clone(), Arc::clone(manager));
    let open_id = browser_id.clone();
    let visible = state.visible;
    let session_sequence = Some(state.session_sequence);
    let request = cef_engine::OpenRequest::default();
    let open_request = request.clone();
    if visible {
        manager.begin_programmatic_page_focus_for(
            Some(host_window.label()),
            &browser_id,
            std::time::Duration::from_millis(500),
            false,
        );
    }
    let lock_profile = profile.clone();
    let open = crate::ipc::run_blocking(move || {
        let launch = cef_engine::EngineLaunch {
            engine_dir: &engine_dir,
            cache_dir: cache_dir.as_deref(),
            parent,
        };
        cef_engine::open(
            &launch,
            &profile,
            sink,
            &open_id,
            rect,
            &url,
            visible,
            session_sequence,
            &open_request,
        )
        .map_err(IpcError::from)
    });
    if let Err(error) = open_within(open, ENGINE_OPEN_TIMEOUT, || {
        // The open still runs; abandoned, it leaves no tab whenever it gets through.
        cef_engine::abandon_open(&browser_id, &request);
    })
    .await
    {
        if !state.profile_id.is_private() {
            release_desktop_profile_lock_if_idle(&lock_profile);
        }
        return Err(error);
    }
    if !state.profile_id.is_private() {
        update_desktop_profile_lock_engine_pid(&lock_profile).await;
    }
    crate::window_registry::record_owner(app, &browser_id, host_window.label());
    #[cfg(target_os = "linux")]
    if parent == cef_engine::OFFSCREEN_PARENT {
        place_offscreen_tab(&host_window, &browser_id, &bounds, visible);
    }
    Ok(())
}

/// Exclusive per-profile owner locks held by the desktop app while its Chromium engines run.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
static DESKTOP_PROFILE_LOCKS: std::sync::LazyLock<
    parking_lot::Mutex<
        std::collections::HashMap<
            String,
            Arc<parking_lot::Mutex<crate::browser::profile_lock::ProfileOwnerLock>>,
        >,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Resolves the Chromium profile directory for `profile`, consulting `profileDirs` in the daemon
/// browser registry when available and keeping `"remote-headless"` in place without renaming it.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn resolve_desktop_cef_profile_dir<R: tauri::Runtime>(
    app: &AppHandle<R>,
    profile: &str,
) -> Result<std::path::PathBuf, IpcError> {
    let root = engine_data_dir(app)?;
    if profile == crate::browser::profile_lock::LEGACY_HEADLESS_PROFILE_ID {
        return Ok(crate::remote::headless_browser_backend::headless_profile_dir(&root));
    }
    let mut dir_id = profile.to_string();
    let daemon = app
        .try_state::<Arc<crate::daemon::DaemonClient>>()
        .map(|state| Arc::clone(state.inner()));
    if let Some(daemon) = daemon {
        if let Ok(snapshot) = daemon.browser_registry_get(None).await {
            if let Some(mapped) = snapshot.profile_dirs.get(profile) {
                if crate::browser::profile_lock::is_safe_profile_dir_segment(mapped) {
                    dir_id = mapped.clone();
                }
            }
        }
    }
    crate::browser::profile_lock::resolve_profile_storage_dir(&root, &dir_id)
        .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error.to_string()))
}

/// Acquires `<cache_dir>/ferryx-owner.lock` for the desktop app, requesting safe handover from
/// the daemon if the daemon currently owns `profile`. Returns typed `BROWSER_PROFILE_IN_USE`
/// with `blockingTabs` if the daemon profile has active leases, viewers, or unsaved form input.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn acquire_desktop_profile_lock<R: tauri::Runtime>(
    app: &AppHandle<R>,
    profile: &str,
    cache_dir: &std::path::Path,
) -> Result<(), IpcError> {
    use crate::browser::profile_lock::{ProfileLockError, ProfileOwnerKind, ProfileOwnerLock};
    use crate::daemon::protocol::ProfileHandoverResult;

    if DESKTOP_PROFILE_LOCKS.lock().contains_key(profile) {
        return Ok(());
    }

    let try_lock = |dir: std::path::PathBuf| async move {
        crate::ipc::run_blocking(move || {
            Ok(ProfileOwnerLock::try_acquire(
                &dir,
                ProfileOwnerKind::Desktop,
                None,
            ))
        })
        .await
        .unwrap_or_else(|error| Err(ProfileLockError::Io(error.message)))
    };

    match try_lock(cache_dir.to_path_buf()).await {
        Ok(lock) => {
            DESKTOP_PROFILE_LOCKS
                .lock()
                .insert(profile.to_string(), Arc::new(parking_lot::Mutex::new(lock)));
            Ok(())
        }
        Err(ProfileLockError::Held { holder }) => {
            let owned_by_daemon = holder
                .as_ref()
                .is_some_and(|rec| rec.owner == ProfileOwnerKind::Daemon);
            if owned_by_daemon {
                let daemon = app
                    .try_state::<Arc<crate::daemon::DaemonClient>>()
                    .map(|state| Arc::clone(state.inner()));
                if let Some(daemon) = daemon {
                    match daemon.browser_profile_handover(profile).await {
                        Ok(ProfileHandoverResult::HandedOver { .. }) => {
                            if let Ok(lock) = try_lock(cache_dir.to_path_buf()).await {
                                DESKTOP_PROFILE_LOCKS.lock().insert(
                                    profile.to_string(),
                                    Arc::new(parking_lot::Mutex::new(lock)),
                                );
                                return Ok(());
                            }
                        }
                        Ok(ProfileHandoverResult::InUse { blocking_tabs, .. }) => {
                            return Err(IpcError::new(
                                IpcErrorCode::Custom("BROWSER_PROFILE_IN_USE".into()),
                                format!(
                                    "browser profile '{profile}' is currently in use by the headless daemon"
                                ),
                            )
                            .with_details(serde_json::json!({
                                "profileId": profile,
                                "owner": "daemon",
                                "blockingTabs": blocking_tabs,
                            })));
                        }
                        Err(error) => {
                            tracing::warn!(
                                %profile,
                                %error,
                                "could not request daemon handover for browser profile"
                            );
                        }
                    }
                }
            }
            let owner = holder
                .map(|rec| rec.owner.as_str().to_string())
                .unwrap_or_else(|| "other".to_string());
            Err(IpcError::new(
                IpcErrorCode::Custom("BROWSER_PROFILE_IN_USE".into()),
                format!("browser profile '{profile}' is currently owned by {owner}"),
            )
            .with_details(serde_json::json!({
                "profileId": profile,
                "owner": owner,
            })))
        }
        Err(error) => Err(IpcError::new(
            IpcErrorCode::InternalError,
            format!("failed to acquire profile owner lock for '{profile}': {error}"),
        )),
    }
}

/// Records the desktop Chromium engine's PID inside `<profile dir>/ferryx-owner.lock`.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn update_desktop_profile_lock_engine_pid(profile: &str) {
    let Some(pid) = crate::browser::cef_engine::engine_pid(profile) else {
        return;
    };
    let Some(lock) = DESKTOP_PROFILE_LOCKS.lock().get(profile).cloned() else {
        return;
    };
    let _ = crate::ipc::run_blocking(move || {
        let _ = lock.lock().update_engine_pid(Some(pid));
        Ok(())
    })
    .await;
}

/// Releases the desktop's `<profile dir>/ferryx-owner.lock` once its Chromium engine has
/// exited cleanly (flushing cookies/storage). Re-checks whether the engine restarted before
/// dropping the lock.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn release_desktop_profile_lock_if_idle(profile: &str) {
    if crate::browser::cef_engine::is_running(profile) {
        return;
    }
    if !DESKTOP_PROFILE_LOCKS.lock().contains_key(profile) {
        return;
    }
    let profile = profile.to_string();
    let release = move || {
        crate::browser::cef_engine::wait_profile_engine_exited(
            &profile,
            crate::browser::cef_engine::PREVIOUS_ENGINE_EXIT_TIMEOUT,
        );
        if !crate::browser::cef_engine::is_running(&profile) {
            let removed = DESKTOP_PROFILE_LOCKS.lock().remove(&profile);
            drop(removed);
        }
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(release);
    } else {
        release();
    }
}

/// How long a tab create waits for its engine to take the tab: past the up to 10 s a quitting
/// engine of the profile gets before it is ended, and the launch queue behind it.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
const ENGINE_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs `open` for at most `limit`. A stuck open is the typed `TIMEOUT` error with the reason
/// `engine_open_timeout`, and `abandon` gives the open up so it leaves no tab, whenever it gets
/// through; the create then fails instead of holding its caller and every create behind it.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn open_within(
    open: impl std::future::Future<Output = Result<(), IpcError>>,
    limit: std::time::Duration,
    abandon: impl FnOnce(),
) -> Result<(), IpcError> {
    match tokio::time::timeout(limit, open).await {
        Ok(opened) => opened,
        Err(_) => {
            abandon();
            Err(IpcError::new(
                IpcErrorCode::Timeout,
                format!(
                    "the Chromium engine did not take the tab within {} s",
                    limit.as_secs()
                ),
            )
            .with_details(serde_json::json!({ "reason": "engine_open_timeout" })))
        }
    }
}

/// Gives an off-screen tab its subsurface on `window` and places it over the pane: the
/// device scale, the frame size the engine paints, and the surface position.
#[cfg(target_os = "linux")]
fn place_offscreen_tab<R: tauri::Runtime>(
    window: &tauri::Window<R>,
    browser_id: &str,
    bounds: &LogicalRect,
    visible: bool,
) {
    use crate::browser::cef_engine;
    let fresh = match cef_engine::wayland_osr::attach(browser_id, window) {
        Ok(fresh) => fresh,
        Err(reason) => {
            tracing::warn!(%browser_id, reason = reason.token(), "no surface for an off-screen Chromium tab");
            return;
        }
    };
    cef_engine::set_offscreen_scale(browser_id, window.scale_factor().unwrap_or(1.0));
    cef_engine::wayland_osr::place(browser_id, bounds);
    if fresh {
        // A new subsurface shows nothing until the engine paints again: showing the tab makes
        // it repaint the whole page.
        cef_engine::set_visible(browser_id, visible);
    } else {
        cef_engine::wayland_osr::set_visible(browser_id, visible);
    }
}

/// Ends a load the engine refused to start, with `message` as its error.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn end_failed_engine_load<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    message: &str,
) {
    if let Ok(state) = manager.update_navigation_state(
        browser_id,
        None,
        None,
        Some(false),
        None,
        None,
        Some(message.to_string()),
    ) {
        emit_session_state(app, &state);
    }
}

/// Whether `state` is a Chromium-engine tab its engine no longer serves: the engine crashed
/// past its restart budget, so only reopening the tab brings it back. A tab whose open is still
/// running (`opening`) is not in the engine yet, and is not gone. Both flags come from one
/// [`sample_engine_tab`].
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn is_engine_tab_gone(state: &BrowserState, is_cef_tab: bool, opening: bool) -> bool {
    state.engine == crate::browser::BrowserEngine::Chromium && !is_cef_tab && !opening
}

/// `(opening, is_cef_tab)` for `browser_id`, sampled in that order: an open puts the tab in the
/// engine's table before it ends the opening state, so an open ending between the two reads
/// shows up as opening and served, never as neither (which would look gone).
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn sample_engine_tab(browser_id: &str) -> (bool, bool) {
    sample_engine_tab_with(
        || crate::browser::cef_engine::is_opening(browser_id),
        || crate::browser::cef_engine::is_cef_tab(browser_id),
    )
}

#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn sample_engine_tab_with(
    opening: impl FnOnce() -> bool,
    is_cef_tab: impl FnOnce() -> bool,
) -> (bool, bool) {
    let opening = opening();
    (opening, is_cef_tab())
}

/// Reopens a tab whose engine gave up on it (see [`is_engine_tab_gone`]) at `url`, through
/// the same path that created it, in the window that owns it. The caller already started the
/// load; a failure ends it with the reason.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn reopen_engine_tab<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    url: String,
) -> Result<(), IpcError> {
    let open = async {
        let state = manager.get_state(browser_id)?;
        let data_dir = engine_data_dir(app)?;
        let engine_dir = crate::browser::cef_engine::engine_dir(&data_dir).ok_or_else(|| {
            BrowserError::CreateFailed("the Chromium engine is no longer installed".into())
        })?;
        let window = crate::window_registry::window_for_session(app, browser_id);
        open_cef_tab(app, manager, &state, engine_dir, url.clone(), window).await
    };
    reopen_engine_tab_with(app, manager, browser_id, &url, open).await
}

/// Runs `open` (which opens the tab at `url`) for a gone tab unless an open of it already runs
/// (that open serves this load, so `open` is dropped unpolled). A failure ends the load with
/// the reason.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn reopen_engine_tab_with<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    url: &str,
    open: impl std::future::Future<Output = Result<(), IpcError>>,
) -> Result<(), IpcError> {
    let Some(opening) = crate::browser::cef_engine::begin_opening(browser_id) else {
        return Ok(());
    };
    let reopened = open.await;
    match &reopened {
        Ok(()) => finish_engine_open(app, manager, browser_id, opening, url),
        Err(error) => end_failed_engine_load(app, manager, browser_id, &error.message),
    }
    reopened
}

/// Ends the opening state of a tab the engine now holds at `opened_url`, and sends the engine
/// the navigation made while the open ran, unless it went to that same page. That navigation
/// gets its own load (URL, generation, `loading`) before it is sent, as any navigation does, so
/// its events can never arrive ahead of the load they end, and the opened page's late address
/// and load end are dropped (`superseded_url`). The tab is open either way: a refused
/// navigation only ends its load with the reason.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn finish_engine_open<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    opening: crate::browser::cef_engine::OpeningTab,
    opened_url: &str,
) {
    let Some(url) = opening.finish().filter(|url| url != opened_url) else {
        return;
    };
    // The URL passed its caller's policy when it was queued.
    match manager.begin_superseding_load(browser_id, &url, opened_url) {
        Ok(state) => emit_session_state(app, &state),
        Err(error) => {
            tracing::warn!(%browser_id, %error, "could not start the load of a queued navigation");
            return;
        }
    }
    if let Err(error) = crate::browser::cef_engine::navigate(browser_id, &url) {
        tracing::warn!(%browser_id, %error, "could not send a navigation made while the tab opened");
        // The engine still shows the opened page, so its events count again.
        manager.end_superseding(browser_id);
        end_failed_engine_load(app, manager, browser_id, &error.to_string());
    }
}

/// Reloads an engine tab: the engine reloads a tab it serves, a tab whose open still runs keeps
/// that open (it loads the page anew), and a tab the engine gave up on is reopened. `Ok(None)`
/// when `browser_id` is not an engine tab, which the caller reloads in its webview instead.
/// Every reload surface (the toolbar, the CLI, remote drivers) goes through here.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub(crate) async fn reload_engine_tab<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    ignore_cache: bool,
) -> Result<Option<BrowserState>, IpcError> {
    use crate::browser::cef_engine;
    let (opening, is_cef_tab) = sample_engine_tab(browser_id);
    let gone = is_engine_tab_gone(&manager.get_state(browser_id)?, is_cef_tab, opening);
    let opening = opening && !is_cef_tab;
    if !(is_cef_tab || gone || opening) {
        return Ok(None);
    }
    let state = manager.begin_reload(browser_id)?;
    emit_session_state(app, &state);
    // The crash Reload button: the engine gave up on this tab, so it is opened again.
    if gone {
        reopen_engine_tab(app, manager, browser_id, state.url.clone()).await?;
    } else if is_cef_tab {
        // A restarting engine refuses the command; the load must not spin until the watchdog.
        if let Err(error) = cef_engine::reload(browser_id, ignore_cache) {
            end_failed_engine_load(app, manager, browser_id, &error.to_string());
            return Err(error.into());
        }
    }
    Ok(Some(state))
}

/// Starts the profile's Chromium engine without opening a tab (Settings > Extensions talks to
/// it) in the focused app window, with the same data dir and event sink as the profile's tabs.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub(crate) async fn ensure_cef_engine<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    profile: &BrowserProfileId,
    engine_dir: std::path::PathBuf,
) -> Result<(), IpcError> {
    use crate::browser::cef_engine;
    let host_window = crate::window_registry::focused_window(app)
        .ok_or_else(|| BrowserError::CreateFailed("no app window available".into()))?;
    #[cfg(target_os = "windows")]
    let parent = host_window
        .hwnd()
        .map(|hwnd| hwnd.0 as isize)
        .map_err(|error| BrowserError::CreateFailed(format!("app window handle: {error}")))?;
    #[cfg(target_os = "macos")]
    let parent = cef_engine::window_number(&host_window)
        .ok_or_else(|| BrowserError::CreateFailed("app window number unavailable".into()))?;
    #[cfg(target_os = "linux")]
    let parent = cef_engine::engine_parent(&host_window).map_err(|reason| {
        BrowserError::CreateFailed(format!(
            "this Wayland window cannot show Chromium tabs ({})",
            reason.token()
        ))
    })?;
    let profile_id = profile.as_str().to_string();
    let cache_dir = if profile.is_private() {
        None
    } else {
        Some(resolve_desktop_cef_profile_dir(app, &profile_id).await?)
    };
    if let Some(dir) = cache_dir.as_deref() {
        acquire_desktop_profile_lock(app, &profile_id, dir).await?;
    }
    let sink = cef_event_sink(app.clone(), Arc::clone(manager));
    let lock_profile = profile_id.clone();
    let result = crate::ipc::run_blocking(move || {
        let launch = cef_engine::EngineLaunch {
            engine_dir: &engine_dir,
            cache_dir: cache_dir.as_deref(),
            parent,
        };
        cef_engine::ensure_running(&launch, &profile_id, sink).map_err(IpcError::from)
    })
    .await;
    if result.is_err() && !profile.is_private() {
        release_desktop_profile_lock_if_idle(&lock_profile);
    } else if result.is_ok() && !profile.is_private() {
        update_desktop_profile_lock_engine_pid(&lock_profile).await;
    }
    result
}

/// Applies a Chromium engine's events: page state to the tab, a closed browser to a closed tab,
/// and a window the engine opened on its own (a new tab, a sign-in popup) to a new tab.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn cef_event_sink<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: Arc<BrowserManager>,
) -> crate::browser::cef_engine::EventSink {
    use crate::browser::cef_engine::{self, Event};
    use crate::browser::manager::EngineLoadEvent;
    let emit_app = app.clone();
    let emit: cef_engine::challenges::Emit =
        Arc::new(move |name: &str, payload: serde_json::Value| {
            if let Err(error) = emit_app.emit(name, payload) {
                tracing::warn!(%error, event = name, "could not emit a CEF challenge event");
            }
        });
    Arc::new(move |profile: &str, event: Event| {
        // Certificate and login challenges; a crash also ends the engine's held challenges.
        let Some(event) = cef_engine::challenges::handle_event(&manager, profile, event, &emit)
        else {
            return;
        };
        // Downloads, find, PDF, file chooser and page notifications.
        let Some(event) =
            crate::ipc::browser_system::handle_cef_event(&app, &manager, profile, event)
        else {
            return;
        };
        let (browser_id, update) = match event {
            Event::Created { tab, .. } => {
                cef_engine::repaint(&tab);
                // Every new engine browser (an open, a reopen, a restarted engine) gets the probe
                // that offers the system engine when its media cannot play.
                tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                    crate::browser::codec_fallback::arm_engine_tab(&tab).await
                }));
                return;
            }
            Event::Address { tab, url } => {
                crate::ipc::default_browser::on_cef_address(&app, &manager, &tab, &url);
                // The page a navigation queued during the open replaced reports in late.
                if manager.drops_superseded_engine_event(&tab, EngineLoadEvent::Address(&url)) {
                    return;
                }
                let update =
                    manager.update_navigation_state(&tab, Some(url), None, None, None, None, None);
                (tab, update)
            }
            Event::Title { tab, title } => {
                let update = manager.update_navigation_state(
                    &tab,
                    None,
                    Some(title),
                    None,
                    None,
                    None,
                    None,
                );
                (tab, update)
            }
            Event::Loading {
                tab,
                loading,
                can_go_back,
                can_go_forward,
                url,
            } => {
                let kind = if loading {
                    EngineLoadEvent::Started
                } else {
                    EngineLoadEvent::Finished(url.as_deref())
                };
                if manager.drops_superseded_engine_event(&tab, kind) {
                    return;
                }
                // A main-frame load start is a new document even at the same URL (an engine
                // reload, a form post), so refs observed on the previous one must go stale.
                let update = if loading {
                    manager.begin_engine_load(&tab, can_go_back, can_go_forward)
                } else {
                    manager.update_navigation_state(
                        &tab,
                        None,
                        None,
                        Some(false),
                        Some(can_go_back),
                        Some(can_go_forward),
                        None,
                    )
                };
                (tab, update)
            }
            Event::Closed { tab, reason } => {
                use crate::browser::model::BrowserCloseReason;
                let reason = match reason {
                    cef_engine::ClosedReason::Page => BrowserCloseReason::Closed,
                    cef_engine::ClosedReason::CreateFailed => BrowserCloseReason::CreateFailed,
                    cef_engine::ClosedReason::EngineExited => BrowserCloseReason::EngineExited,
                };
                // The closed window's own session: a newer session reopened under this id
                // since then must not be closed by it.
                // A page close of a tab the engine table no longer holds is late: Ferryx closes
                // a tab before forgetting it, and the engine reports no close for it then. It
                // names no session, and a close without one ends whatever session the id has
                // now (here and in the UI), so it goes no further.
                if reason == BrowserCloseReason::Closed && !cef_engine::is_cef_tab(&tab) {
                    return;
                }
                let session_sequence = cef_engine::tab_session_sequence(&tab)
                    .or_else(|| manager.session_sequence(&tab));
                let _ = app.emit(
                    crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
                    crate::browser::model::BrowserCloseRequestedPayload {
                        browser_id: tab,
                        reason,
                        session_sequence,
                    },
                );
                if reason == BrowserCloseReason::EngineExited {
                    release_desktop_profile_lock_if_idle(profile);
                }
                return;
            }
            // The tabs stay open: a restarting engine reloads them, otherwise the UI offers Reload.
            Event::Crashed { tabs } => {
                let mut crashed_tabs = Vec::with_capacity(tabs.len());
                for crashed in tabs {
                    if let Ok(state) = manager.update_navigation_state(
                        &crashed.tab,
                        None,
                        None,
                        Some(false),
                        None,
                        None,
                        None,
                    ) {
                        emit_session_state(&app, &state);
                    }
                    crashed_tabs.push(crate::browser::model::BrowserEngineCrashedTab {
                        browser_id: crashed.tab,
                        url: crashed.url,
                    });
                }
                let will_retry = cef_engine::will_restart(profile);
                let _ = app.emit(
                    crate::browser::model::BROWSER_ENGINE_CRASHED_EVENT,
                    crate::browser::model::BrowserEngineCrashedPayload {
                        profile: profile.to_string(),
                        tabs: crashed_tabs,
                        will_retry,
                    },
                );
                if !will_retry {
                    release_desktop_profile_lock_if_idle(profile);
                }
                return;
            }
            Event::Popup {
                popup,
                url,
                disposition,
                opener,
                ..
            } => {
                adopt_cef_popup(
                    &app,
                    &manager,
                    profile,
                    popup,
                    url,
                    disposition.as_deref(),
                    opener.as_deref(),
                );
                return;
            }
            // DevTools answers go to their caller in `cef_engine`, never to the sink.
            Event::Devtools { .. } => return,
            Event::PermissionRequest {
                tab,
                request,
                kinds,
                origin,
            } => {
                crate::browser::site_permissions::cef_request(profile, tab, request, kinds, origin);
                return;
            }
            Event::PermissionDismissed { request, .. } => {
                crate::browser::site_permissions::cef_dismissed(profile, request);
                return;
            }
            Event::MediaAccess { tab, video, audio } => {
                crate::browser::site_permissions::cef_media_access(&tab, video, audio);
                return;
            }
            Event::OsrCursor { tab, cursor } => {
                let _ = app.emit(
                    crate::ipc::browser_osr::BROWSER_OSR_CURSOR_EVENT,
                    serde_json::json!({ "browserId": tab, "cursor": cursor }),
                );
                return;
            }
            Event::OsrCaret { tab, rect } => {
                let _ = app.emit(
                    crate::ipc::browser_osr::BROWSER_OSR_CARET_EVENT,
                    serde_json::json!({ "browserId": tab, "x": rect.x, "y": rect.y, "width": rect.width, "height": rect.height }),
                );
                return;
            }
            Event::OsrContextMenu {
                tab,
                request_id,
                x,
                y,
                payload_json,
            } => {
                let parsed = serde_json::from_str::<serde_json::Value>(&payload_json)
                    .ok()
                    .and_then(|value| match value {
                        serde_json::Value::Array(items)
                            if !items.is_empty() && items.len() <= 256 =>
                        {
                            Some(serde_json::Value::Array(items))
                        }
                        _ => None,
                    });
                let Some(items) = parsed else {
                    tracing::warn!(%tab, request_id, "dropping malformed or empty OSR context menu payload");
                    let _ = cef_engine::offscreen_input(
                        ferryx_browser_engine_protocol::Command::OsrContextMenuSelect {
                            tab,
                            request_id,
                            command_id: None,
                        },
                    );
                    return;
                };
                if app
                    .emit(
                        crate::ipc::browser_osr::BROWSER_OSR_CONTEXT_MENU_EVENT,
                        serde_json::json!({
                            "browserId": tab,
                            "requestId": request_id,
                            "x": x,
                            "y": y,
                            "items": items,
                        }),
                    )
                    .is_err()
                {
                    let _ = cef_engine::offscreen_input(
                        ferryx_browser_engine_protocol::Command::OsrContextMenuSelect {
                            tab,
                            request_id,
                            command_id: None,
                        },
                    );
                }
                return;
            }
            Event::FormSubmitted { tab, payload } => {
                crate::ipc::browser_vault::handle_form_submitted(&app, &manager, &tab, &payload);
                return;
            }
            // A pane shortcut pressed while the page had keyboard focus: the same event the
            // other native key sources emit, so the pane's tools answer it as from Ferryx.
            Event::Accelerator { tab, chord } => {
                match cef_engine::accelerator_action(chord) {
                    Some(cef_engine::EngineAccelerator::Pane(action)) => {
                        let _ = app.emit(
                            crate::browser::BROWSER_SHORTCUT_REQUESTED_EVENT,
                            crate::browser::BrowserShortcutRequestedPayload {
                                browser_id: tab,
                                action: action.to_string(),
                            },
                        );
                    }
                    Some(cef_engine::EngineAccelerator::HideOthers) => {
                        cef_engine::hide_other_applications();
                    }
                    None => {}
                }
                return;
            }
            Event::Focused { tab } => {
                note_user_page_focused(&app, &manager, None, &tab);
                return;
            }
            // Cmd+Q or the Quit item of a macOS engine, an application of its own (F3 todo 36):
            // Ferryx quits as from its own Quit item, which ends its engines.
            Event::QuitRequested => {
                tracing::info!(%profile, "the Chromium engine asked Ferryx to quit");
                app.exit(0);
                return;
            }
            Event::DevtoolsEvent {
                tab,
                method,
                params,
                ..
            } if method == "Runtime.bindingCalled" => {
                let params: Option<serde_json::Value> = serde_json::from_str(&params).ok();
                // The element picker's call from Ferryx's isolated world: one armed pick, one
                // event, exactly as the system webview's trusted bridge reports it.
                if let Some(token) = params
                    .as_ref()
                    .and_then(crate::browser::agent::cef_backend::picked_token)
                {
                    if manager.consume_pick_token(&tab, token) {
                        let _ = app.emit(
                            BROWSER_ELEMENT_PICKED_EVENT,
                            BrowserElementPickedPayload { browser_id: tab },
                        );
                    } else {
                        tracing::warn!(
                            browser_id = %tab,
                            "an element pick without an armed token was ignored"
                        );
                    }
                    return;
                }
                let kind = params
                    .as_ref()
                    .and_then(crate::browser::codec_fallback::parse_binding_call);
                if let Some(kind) = kind {
                    let _ = app.emit(
                        crate::browser::codec_fallback::BROWSER_MEDIA_UNSUPPORTED_EVENT,
                        crate::browser::codec_fallback::BrowserMediaUnsupported {
                            browser_id: tab,
                            kind,
                        },
                    );
                }
                return;
            }
            _ => return,
        };
        if let Ok(state) = update {
            emit_session_state(&app, &state);
            // The engine paints a page's first frame after it reports the change.
            cef_engine::repaint(&browser_id);
        }
    })
}

/// Gives a window the engine opened on its own a Ferryx tab of the same profile.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn adopt_cef_popup<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    profile: &str,
    popup: u32,
    url: String,
    disposition: Option<&str>,
    opener: Option<&str>,
) {
    // The engine only reports popups that came from a user gesture (`popup_decision`).
    tracing::debug!(%profile, popup, ?disposition, ?opener, "adopting an engine window");
    // Host-side popup cap per opener, as for system-webview tabs. Over the cap the window is
    // closed at once, so it never shows and is not kept.
    if let Some(opener) =
        opener.filter(|opener| !manager.admit_popup_open(opener, std::time::Instant::now()))
    {
        tracing::warn!(%profile, popup, opener, "{}", crate::browser::bridge::DENY_POPUP_RATE);
        crate::browser::cef_engine::discard_popup(profile, popup);
        return;
    }
    let request = CreateBrowserRequest {
        browser_id: None,
        workspace_id: None,
        worktree_path: None,
        // The page is already loading in the engine; the address event brings the real URL.
        url: if url.starts_with("http") {
            url
        } else {
            "about:blank".to_string()
        },
        profile: BrowserProfileId::from_id(profile),
        zoom_factor: None,
        bounds: None,
        visible: Some(false),
    };
    let state = match manager.register_session(request) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, %profile, popup, "could not give an engine window a tab");
            return;
        }
    };
    record_session_created(&state.browser_id);
    let state = match manager.set_engine(&state.browser_id, crate::browser::BrowserEngine::Chromium)
    {
        Ok(state) => state,
        Err(error) => {
            discard_failed_session(manager, &state.browser_id);
            tracing::warn!(%error, "could not give an engine window a tab");
            return;
        }
    };
    if !crate::browser::cef_engine::adopt(
        profile,
        &state.browser_id,
        popup,
        Some(state.session_sequence),
    ) {
        discard_failed_session(manager, &state.browser_id);
        return;
    }
    // The engine opened it from the page the user works in.
    if let Some(window) = crate::window_registry::focused_window(app) {
        crate::window_registry::record_owner(app, &state.browser_id, window.label());
    }
    let _ = app.emit(
        crate::browser::guest::BROWSER_SESSION_CREATED_EVENT,
        crate::browser::model::BrowserSessionCreatedPayload {
            browser: state,
            workspace_id: None,
            // Middle-click / Cmd-click: the tab lands in the strip without taking focus.
            background: disposition == Some("new_background_tab"),
        },
    );
}

/// The host receiver the platform bridge calls with `(browser_id, raw envelope, attestation)`.
/// It may run on any thread, so it only parses and hands off to the async dispatcher.
pub(crate) fn trusted_bridge_sink<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: Arc<BrowserManager>,
) -> crate::browser::bridge::BridgeSink {
    Arc::new(move |browser_id: &str, raw: &str, attestation| {
        // A login submission from the vault capture script in the same isolated world.
        if attestation == crate::browser::bridge::Attestation::IsolatedWorld
            && crate::browser::vault::is_capture_envelope(raw)
        {
            crate::ipc::browser_vault::handle_form_submitted(&app, &manager, browser_id, raw);
            return;
        }
        // The page's JavaScript dialog opened or closed (guest bridge passthrough). Bookkeeping
        // only: it names the dialog when an evaluation times out behind it, and opens nothing.
        // Checked before media, whose cheap pre-check would take a dialog text saying "media".
        if attestation == crate::browser::bridge::Attestation::IsolatedWorld {
            if let Some(dialog) = crate::browser::guest::parse_dialog_envelope(raw) {
                if let Ok(label) = manager.get_webview_label(browser_id) {
                    note_webview_dialog(&label, dialog);
                }
                return;
            }
        }
        // A Now Playing report from the media-session reporter in the same isolated world. Only
        // the isolated world can reach this envelope: the values are page-controlled text, so a
        // page-sourced report is never admitted.
        if attestation == crate::browser::bridge::Attestation::IsolatedWorld
            && crate::browser::media::is_media_envelope(raw)
        {
            // Only a tab the manager still knows can report: a late report from a closed tab is
            // dropped instead of resurrecting a card for it.
            if manager.get_state(browser_id).is_ok() {
                crate::browser::media::handle_media_envelope(&app, browser_id, raw);
            }
            return;
        }
        let action = match crate::browser::bridge::parse_envelope(raw) {
            Ok(action) => action,
            Err(error) => {
                tracing::warn!(browser_id = %browser_id, %error, "rejected a trusted bridge envelope");
                return;
            }
        };
        // A scripted-open note is host bookkeeping for the native new-window request that
        // follows it (handle_native_new_window), recorded before that request can arrive. Only
        // the isolated world vouches for it; it never reaches admission.
        if let crate::browser::bridge::TrustedAction::ScriptedOpen { url } = &action {
            if attestation == crate::browser::bridge::Attestation::IsolatedWorld {
                manager.note_scripted_open(browser_id, url, std::time::Instant::now());
            }
            return;
        }
        // Claimed here, before the hand-off, so Windows' native new-window request for the same
        // click sees it whatever thread runs first (see handle_native_new_window).
        if let (
            crate::browser::bridge::TrustedAction::PopupOpen { url, handle },
            crate::browser::bridge::Attestation::IsolatedWorld,
        ) = (&action, attestation)
        {
            let now = std::time::Instant::now();
            if let crate::browser::manager::BrokerPopupClaim::OpenedNatively { tab } =
                manager.claim_broker_popup(browser_id, url, now)
            {
                // The native request already opened this click as `tab`: bind this page's popup
                // handle to it so the handle's postMessage, close and closed state reach that tab.
                if !crate::browser::popup::link(&tab, browser_id, handle) {
                    // The page closed this handle before the bind, so the tab it asked for must
                    // not stay open, and its host-made link must not outlive it.
                    tracing::debug!(browser_id = %browser_id, %tab, "the popup handle closed before it was bound; closing the tab");
                    crate::browser::popup::unlink(&tab);
                    // The UI's create may still be on its way; it is refused when it arrives.
                    if manager.get_state(&tab).is_err() {
                        manager.mark_closed_before_create(&tab);
                    }
                    let app = app.clone();
                    let manager = Arc::clone(&manager);
                    tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                        let _ = app.emit(
                            crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
                            crate::browser::model::BrowserCloseRequestedPayload {
                                browser_id: tab.clone(),
                                reason: crate::browser::model::BrowserCloseReason::Closed,
                                session_sequence: manager.session_sequence(&tab),
                            },
                        );
                        if let Err(error) = close_browser_session(&app, &manager, &tab, None).await
                        {
                            tracing::debug!(%error, %tab, "the closed handle's tab was not open yet");
                        }
                    }));
                    return;
                }
                tracing::debug!(browser_id = %browser_id, url = %url, %tab, "popup already opened from the native new-window request");
                return;
            }
        }
        let app = app.clone();
        let manager = Arc::clone(&manager);
        let browser_id = browser_id.to_string();
        tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
            dispatch_trusted_action(&app, &manager, &browser_id, action, attestation).await;
        }));
    })
}

/// Gates one class (a) request through [`crate::browser::bridge::admit`] and carries out the
/// decision. These are the actions the page route used to deliver by navigation.
pub(crate) async fn dispatch_trusted_action<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    action: crate::browser::bridge::TrustedAction,
    attestation: crate::browser::bridge::Attestation,
) -> crate::browser::bridge::Decision {
    use crate::browser::bridge::{admit, AdmitCtx, BridgeEmit, Decision};

    let state = match manager.get_state(browser_id) {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(%error, "trusted bridge action for an unknown browser");
            return Decision::Deny("unknown browser session");
        }
    };
    let armed = manager.armed_pick_token(browser_id);
    let native = manager.recent_native_user_initiated(browser_id);
    let ctx = AdmitCtx {
        is_popup: crate::browser::popup::lookup(browser_id).is_some(),
        armed_pick_token: armed.as_deref(),
        recent_native_user_initiated: &native,
        now: std::time::Instant::now(),
    };
    let decision = admit(action, attestation, state.trusted_bridge, &ctx);
    // Host-side popup cap per opener, on top of the broker's one-open-per-activation rule.
    let decision = match decision {
        Decision::Emit(BridgeEmit::PopupOpen { .. })
            if !manager.admit_popup_open(browser_id, std::time::Instant::now()) =>
        {
            Decision::Deny(crate::browser::bridge::DENY_POPUP_RATE)
        }
        other => other,
    };
    let emit_download = |target_url: String, requires_confirmation: bool| {
        let _ = app.emit(
            BROWSER_DOWNLOAD_REQUESTED_EVENT,
            BrowserDownloadRequestedPayload {
                browser_id: browser_id.to_string(),
                target_url,
                requires_confirmation,
            },
        );
    };
    match &decision {
        Decision::Emit(BridgeEmit::Download { url }) => emit_download(url.clone(), false),
        Decision::NeedsConfirmation(BridgeEmit::Download { url }) => {
            emit_download(url.clone(), true)
        }
        Decision::Emit(BridgeEmit::Link {
            url,
            modifier,
            blank,
            background,
        }) => {
            let _ = app.emit(
                BROWSER_LINK_CLICKED_EVENT,
                BrowserLinkClickedPayload {
                    browser_id: browser_id.to_string(),
                    target_url: url.clone(),
                    modifier: *modifier,
                    blank: *blank,
                    background: *background,
                    profile_id: state.profile_id.clone(),
                    worktree_path: state.worktree_path.clone(),
                },
            );
        }
        // Nothing opens until the user confirms the offer; the confirm calls
        // cmd_browser_open_external_scheme, which validates the URL again.
        Decision::NeedsConfirmation(BridgeEmit::ExternalScheme { url }) => {
            offer_new_window(
                app,
                manager,
                browser_id,
                url,
                crate::browser::model::BrowserSchemeKind::External,
            );
        }
        Decision::Emit(BridgeEmit::NavigateInTab { url })
        | Decision::Downgrade(BridgeEmit::NavigateInTab { url }) => {
            if let Err(error) = navigate_browser_session(app, manager, browser_id, url).await {
                tracing::warn!(%error, browser_id = %browser_id, "downgraded link navigation failed");
            }
        }
        Decision::Emit(BridgeEmit::PopupOpen { url, handle }) => {
            // trusted_bridge_sink already claimed this click against Windows' native request.
            // An offer the native request raised for the same URL is settled by this open: the
            // UI takes its prompt down when this request arrives (see App.tsx), so one click
            // never shows a tab and an "Open in new tab?" prompt.
            manager.take_new_window_offer(browser_id, url);
            emit_to_opener_window(
                app,
                browser_id,
                BROWSER_OPEN_REQUESTED_EVENT,
                BrowserOpenRequestedPayload {
                    browser_id: browser_id.to_string(),
                    target_url: url.clone(),
                    profile_id: state.profile_id.clone(),
                    worktree_path: state.worktree_path.clone(),
                    opener_browser_id: Some(browser_id.to_string()),
                    popup_handle: Some(handle.clone()),
                    new_browser_id: None,
                },
            );
        }
        Decision::Emit(BridgeEmit::ElementPicked { token }) => {
            // One arm yields one pick: a replayed token finds nothing armed.
            if manager.consume_pick_token(browser_id, token) {
                let _ = app.emit(
                    BROWSER_ELEMENT_PICKED_EVENT,
                    BrowserElementPickedPayload {
                        browser_id: browser_id.to_string(),
                    },
                );
            } else {
                return Decision::Deny(crate::browser::bridge::DENY_PICK_TOKEN);
            }
        }
        Decision::Emit(BridgeEmit::CloseSelf) => {
            let _ = app.emit(
                crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
                crate::browser::model::BrowserCloseRequestedPayload {
                    browser_id: browser_id.to_string(),
                    reason: crate::browser::model::BrowserCloseReason::Closed,
                    // The session the page asked from, read when its message arrived.
                    session_sequence: Some(state.session_sequence),
                },
            );
        }
        Decision::Emit(BridgeEmit::GeolocationRefused { origin }) => {
            let _ = app.emit(
                crate::browser::model::BROWSER_PERMISSION_REFUSED_EVENT,
                crate::browser::model::BrowserPermissionRefusedPayload {
                    browser_id: browser_id.to_string(),
                    origin: origin.clone(),
                    kind: "geolocation".to_string(),
                    code: crate::browser::model::GEOLOCATION_UNAVAILABLE_CODE.to_string(),
                },
            );
        }
        // The user answered Ferryx's own prompt; nothing to explain or warn about.
        Decision::Deny(crate::browser::bridge::DENY_GEOLOCATION_ASKED) => {}
        Decision::Deny(reason) => {
            tracing::warn!(browser_id = %browser_id, reason, "trusted bridge action denied");
            let script = crate::browser::popup::page_warning_script(&format!("[ferryx] {reason}"));
            if let Err(error) = eval_browser_session(app, manager, browser_id, &script).await {
                tracing::debug!(%error, "could not report a denied bridge action to the page");
            }
        }
        other => {
            tracing::warn!(browser_id = %browser_id, decision = ?other, "unexpected trusted bridge decision");
        }
    }
    decision
}

#[tauri::command]
pub async fn cmd_browser_create<R: tauri::Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: CreateBrowserRequest,
    opener: Option<crate::browser::BrowserOpenerLink>,
) -> Result<BrowserState, IpcError> {
    create_browser_session_in_window(&app, manager.inner(), request, opener, Some(window)).await
}

#[tauri::command]
pub async fn cmd_browser_open_devtools<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    let state = manager.get_state(&browser_id)?;
    // A Chromium tab opens the engine's own DevTools window.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(&browser_id) {
        return Ok(crate::browser::cef_engine::show_devtools(&browser_id)?);
    }
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    webview.open_devtools();
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_inject_element_picker<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    // A Chromium tab arms the picker through the engine's DevTools (see `cef_backend`).
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(&browser_id) {
        let token = manager.arm_pick_token(&browser_id);
        if let Err(error) =
            crate::browser::agent::cef_backend::arm_element_pick(&browser_id, &token).await
        {
            manager.clear_pick_tokens(&browser_id);
            return Err(error.into());
        }
        // The engine window belongs to another app that cannot become active, so its page gets
        // no mouse moves: the host moves its mouse while the pick is armed.
        #[cfg(target_os = "macos")]
        if !crate::browser::cef_engine::is_offscreen(&browser_id) {
            let host = EngineHoverHost {
                app: app.clone(),
                manager: Arc::clone(manager.inner()),
                browser_id: browser_id.clone(),
                token,
            };
            tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
                let ticks = crate::browser::pick_hover::interval_ticks();
                crate::browser::pick_hover::drive(&host, ticks).await;
            }));
        }
        return Ok(());
    }
    let webview = browser_webview(&app, manager.inner(), &browser_id)?;
    let token = manager.arm_pick_token(&browser_id);
    if let Err(error) = crate::browser::bridge::eval_in_world(
        webview,
        crate::browser::bridge::picker_arm_script(&token),
    )
    .await
    {
        manager.clear_pick_tokens(&browser_id);
        return Err(error.into());
    }
    Ok(())
}

/// The macOS app's side of [`crate::browser::pick_hover`]: an engine tab's pane and the pointer
/// in screen points, and the page's mouse moved through the engine's DevTools.
#[cfg(target_os = "macos")]
struct EngineHoverHost<R: tauri::Runtime> {
    app: AppHandle<R>,
    manager: Arc<BrowserManager>,
    browser_id: String,
    token: String,
}

#[cfg(target_os = "macos")]
impl<R: tauri::Runtime> crate::browser::pick_hover::HoverHost for EngineHoverHost<R> {
    fn armed(&self) -> bool {
        self.manager.armed_pick_token(&self.browser_id).as_deref() == Some(self.token.as_str())
    }

    fn sample(&self) -> Option<(crate::browser::pick_hover::ScreenRect, (f64, f64))> {
        let window = crate::window_registry::window_for_session(&self.app, &self.browser_id)?;
        let bounds = self.manager.get_bounds(&self.browser_id).ok()??;
        let pane = cef_pane_rect(&window, &bounds);
        // tao reads `NSEvent.mouseLocation` (points, top-left origin of the main display) and
        // scales it by the primary display's factor; the pane is in the same points.
        let scale = window
            .primary_monitor()
            .ok()
            .flatten()
            .map_or(1.0, |monitor| monitor.scale_factor());
        let cursor = window.cursor_position().ok()?;
        Some((
            crate::browser::pick_hover::ScreenRect {
                x: f64::from(pane.x),
                y: f64::from(pane.y),
                width: f64::from(pane.width),
                height: f64::from(pane.height),
            },
            (cursor.x / scale, cursor.y / scale),
        ))
    }

    fn zoom(&self) -> f64 {
        self.manager
            .get_state(&self.browser_id)
            .map_or(1.0, |state| state.zoom_factor)
    }

    fn inner_height(&self) -> impl std::future::Future<Output = Option<f64>> + Send {
        let browser_id = self.browser_id.clone();
        async move {
            crate::browser::agent::cef_backend::eval_isolated(&browser_id, "innerHeight")
                .await
                .ok()?
                .trim()
                .parse()
                .ok()
        }
    }

    fn move_to(&self, x: f64, y: f64) -> impl std::future::Future<Output = ()> + Send {
        let browser_id = self.browser_id.clone();
        async move {
            let params = serde_json::json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
                "button": "none",
            });
            if let Err(error) = crate::browser::cef_engine::devtools(
                &browser_id,
                "Input.dispatchMouseEvent",
                params,
                std::time::Duration::from_secs(2),
            )
            .await
            {
                tracing::debug!(%browser_id, %error, "the picker's hover move was not delivered");
            }
        }
    }
}

#[tauri::command]
pub async fn cmd_browser_remove_element_picker<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    manager.clear_pick_tokens(&browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(&browser_id) {
        crate::browser::agent::cef_backend::disarm_element_pick(&browser_id).await?;
        return Ok(());
    }
    let webview = browser_webview(&app, manager.inner(), &browser_id)?;
    crate::browser::bridge::eval_in_world(
        webview,
        crate::browser::bridge::PICKER_DISARM_SCRIPT.to_string(),
    )
    .await?;
    Ok(())
}

/// [`cmd_browser_finish_element_pick`] for a Chromium tab: the pick and the picked element's
/// ref come from the agent's isolated world, the capture from the engine.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn finish_engine_element_pick(
    browser_id: &str,
    png_base64: Option<&str>,
) -> Result<crate::remote::design_mode::DesignModeSnapshot, IpcError> {
    use crate::browser::agent::cef_backend;
    let (raw, element_ref) = cef_backend::read_element_pick(browser_id).await?;
    let json = Some(crate::browser::picker::unwrap_eval_json(raw.as_str()))
        .filter(|value| !value.trim().is_empty() && value != "null" && value != "undefined")
        .ok_or_else(|| IpcError::new(IpcErrorCode::ParseError, "element pick is empty"))?;
    if let Err(error) = cef_backend::disarm_element_pick(browser_id).await {
        tracing::warn!(%error, %browser_id, "could not disarm the element picker");
    }
    let png = match png_base64.map(str::trim).filter(|value| !value.is_empty()) {
        Some(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| IpcError::new(IpcErrorCode::ParseError, e.to_string()))?,
        None => cef_backend::capture(browser_id).await?.bytes,
    };
    let mut snapshot = crate::browser::picker::element_pick_report(&json, &png)
        .map_err(|e| IpcError::new(IpcErrorCode::ParseError, e))?;
    snapshot.element_ref = Some(element_ref);
    Ok(snapshot)
}

fn browser_webview<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) -> Result<tauri::Webview<R>, IpcError> {
    let state = manager.get_state(browser_id)?;
    app.get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label).into())
}

/// The finish step only proceeds for a pick the host admitted (its one-time token was
/// consumed by [`dispatch_trusted_action`]); anything else is the empty-pick error.
fn require_consumed_pick(manager: &BrowserManager, browser_id: &str) -> Result<String, IpcError> {
    manager
        .take_consumed_pick_token(browser_id)
        .ok_or_else(|| IpcError::new(IpcErrorCode::ParseError, "element pick is empty"))
}

#[tauri::command]
pub async fn cmd_browser_finish_element_pick<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    png_base64: Option<String>,
) -> Result<crate::remote::design_mode::DesignModeSnapshot, IpcError> {
    let state = manager.get_state(&browser_id)?;
    require_consumed_pick(manager.inner(), &browser_id)?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(&browser_id) {
        let snapshot = finish_engine_element_pick(&browser_id, png_base64.as_deref()).await?;
        return Ok(stage_element_pick(snapshot, browser_id));
    }
    let webview = browser_webview(&app, manager.inner(), &browser_id)?;
    let raw = crate::browser::bridge::eval_in_world(
        webview.clone(),
        crate::browser::bridge::PICKER_READ_SCRIPT.to_string(),
    )
    .await?;
    let json = Some(crate::browser::picker::unwrap_eval_json(raw.as_str()))
        .filter(|value| !value.trim().is_empty() && value != "null" && value != "undefined")
        .ok_or_else(|| IpcError::new(IpcErrorCode::ParseError, "element pick is empty"))?;
    if let Err(error) = crate::browser::bridge::eval_in_world(
        webview,
        crate::browser::bridge::PICKER_DISARM_SCRIPT.to_string(),
    )
    .await
    {
        tracing::warn!(%error, browser_id = %browser_id, "could not disarm the element picker");
    }
    let png = match png_base64
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(encoded) => base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|e| IpcError::new(IpcErrorCode::ParseError, e.to_string()))?,
        None => {
            crate::browser::capture_browser_snapshot(
                &app,
                &state.webview_label,
                SnapshotOptions::png(),
            )
            .await?
            .bytes
        }
    };
    let snapshot = crate::browser::picker::element_pick_report(&json, &png)
        .map_err(|e| IpcError::new(IpcErrorCode::ParseError, e))?;
    Ok(stage_element_pick(snapshot, browser_id))
}

/// Stamps a finished pick with its tab and time and stages it for design feedback.
fn stage_element_pick(
    mut snapshot: crate::remote::design_mode::DesignModeSnapshot,
    browser_id: String,
) -> crate::remote::design_mode::DesignModeSnapshot {
    snapshot.session_id = browser_id;
    snapshot.timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    crate::remote::design_mode::shared_staging_store().stage(snapshot.clone());
    snapshot
}

#[cfg(test)]
mod trusted_dispatch_tests {
    use super::*;
    use crate::browser::bridge::{
        Attestation, BridgeEmit, Decision, TrustedAction, TrustedBridgeKind, DENY_PICK_TOKEN,
        DENY_SELF_CLOSE_NOT_POPUP,
    };
    use std::sync::Mutex as StdMutex;
    use tauri::Listener;

    fn session(manager: &BrowserManager, id: &str, kind: TrustedBridgeKind) {
        manager
            .register_session(CreateBrowserRequest {
                browser_id: Some(id.into()),
                workspace_id: None,
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: None,
            })
            .unwrap();
        manager.set_trusted_bridge(id, kind).unwrap();
    }

    fn capture(
        app: &tauri::App<tauri::test::MockRuntime>,
        event: &str,
    ) -> Arc<StdMutex<Vec<String>>> {
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        app.listen_any(event, move |event| {
            sink.lock().unwrap().push(event.payload().to_string())
        });
        seen
    }

    /// F_links D1: a broker mailto click goes sink -> dispatch -> offer; the confirm command
    /// must then find that offer, or every external-scheme click fails on confirm.
    #[test]
    fn trusted_bridge_sink_external_scheme_records_the_offer_it_emits() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "ext-1", TrustedBridgeKind::Isolated);
        let (sender, offers) = std::sync::mpsc::channel::<String>();
        let sender = StdMutex::new(sender);
        app.listen_any(
            crate::browser::model::BROWSER_NEW_WINDOW_OFFER_EVENT,
            move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            },
        );
        let sink = trusted_bridge_sink(app.handle().clone(), Arc::clone(&manager));
        sink(
            "ext-1",
            r#"{"v":1,"kind":"externalScheme","url":"mailto:a@b.test"}"#,
            Attestation::IsolatedWorld,
        );
        let payload = offers
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the dispatch emits an offer");
        let offer: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(offer["browserId"], "ext-1");
        assert_eq!(offer["schemeKind"], "external");
        assert!(manager.take_new_window_offer("ext-1", "mailto:a@b.test"));
    }

    /// F_links D2: Windows delivers one window.open click both as the broker's popupOpen and
    /// as a native new-window request, in either order. Whichever arrives second is dropped:
    /// one click opens one tab and raises no offer.
    #[test]
    fn a_popup_click_from_broker_and_native_opens_one_tab_in_either_order() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let (sender, opened) = std::sync::mpsc::channel::<String>();
        let sender = StdMutex::new(sender);
        app.listen_any(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
            let _ = sender.lock().unwrap().send(event.payload().to_string());
        });
        let offers = capture(&app, crate::browser::model::BROWSER_NEW_WINDOW_OFFER_EVENT);
        let sink = trusted_bridge_sink(app.handle().clone(), Arc::clone(&manager));
        let popup_open = r#"{"v":1,"kind":"popupOpen","url":"https://a.test/x","handle":"h1","activationAgeMs":5}"#;
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        let opener = |payload: &str| {
            serde_json::from_str::<serde_json::Value>(payload).unwrap()["openerBrowserId"].clone()
        };

        // Broker first: its tab opens, then the attested native request does nothing.
        session(&manager, "pop-b", TrustedBridgeKind::Isolated);
        manager.record_native_user_initiated("pop-b", url.as_str(), std::time::Instant::now());
        sink("pop-b", popup_open, Attestation::IsolatedWorld);
        let first = opened
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the broker opens the tab");
        assert_eq!(opener(&first), "pop-b");
        handle_native_new_window(app.handle(), &manager, "pop-b", &url);
        assert!(
            opened.try_recv().is_err(),
            "the native request opened a second tab"
        );

        // Native first: its tab opens, then the broker's popupOpen is dropped in the sink. This is
        // the page's window.open, so the shim's scripted-open note comes first.
        session(&manager, "pop-n", TrustedBridgeKind::Isolated);
        manager.record_native_user_initiated("pop-n", url.as_str(), std::time::Instant::now());
        sink(
            "pop-n",
            r#"{"v":1,"kind":"scriptedOpen","url":"https://a.test/x"}"#,
            Attestation::IsolatedWorld,
        );
        handle_native_new_window(app.handle(), &manager, "pop-n", &url);
        let first = opened
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the native request opens the tab");
        // F_links r4 item 3 / r5 N1: a scripted native tab is the opener's popup from the start.
        // The request names the opener and the tab id is already linked to it, so creation builds
        // the tab with a window.opener (is_popup) even before, or without, a broker popupOpen.
        assert_eq!(opener(&first), "pop-n");
        let native_tab = serde_json::from_str::<serde_json::Value>(&first).unwrap()["newBrowserId"]
            .as_str()
            .expect("the native open request names the tab id")
            .to_string();
        assert_eq!(
            crate::browser::popup::lookup(&native_tab).map(|link| link.opener_browser_id),
            Some("pop-n".to_string())
        );
        sink("pop-n", popup_open, Attestation::IsolatedWorld);
        assert!(
            opened.try_recv().is_err(),
            "the broker popupOpen opened a second tab"
        );
        // F_links r3 defect 2: the dropped popupOpen binds the page's handle to the native tab,
        // so the handle's postMessage and close reach that tab.
        assert_eq!(
            crate::browser::popup::popup_for_handle("pop-n", "h1"),
            Some(native_tab.clone())
        );
        crate::browser::popup::unlink(&native_tab);

        assert!(
            offers.lock().unwrap().is_empty(),
            "a duplicate raised an offer: {:?}",
            offers.lock().unwrap()
        );
        assert!(
            manager.offer_new_window("pop-b", "https://probe.test/"),
            "pop-b's offer slot is held"
        );
        assert!(
            manager.offer_new_window("pop-n", "https://probe.test/"),
            "pop-n's offer slot is held"
        );
    }

    /// F_links r3 defect 1: in an Isolated tab an unattested native request that arrives before
    /// the broker's popupOpen opens nothing, so it must not claim the click (which would drop the
    /// popupOpen): the broker alone opens the one tab. On Windows the broker owns the web offer
    /// too, so none is raised. Elsewhere the native request raises one (r4 item 1); the broker's
    /// open for the same URL then takes it, so one click never leaves a tab and a prompt.
    #[test]
    fn an_unattested_native_request_before_the_broker_leaves_the_popup_to_the_broker() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let (sender, opened) = std::sync::mpsc::channel::<String>();
        let sender = StdMutex::new(sender);
        app.listen_any(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
            let _ = sender.lock().unwrap().send(event.payload().to_string());
        });
        let offers = capture(&app, crate::browser::model::BROWSER_NEW_WINDOW_OFFER_EVENT);
        let sink = trusted_bridge_sink(app.handle().clone(), Arc::clone(&manager));
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        session(&manager, "pop-u", TrustedBridgeKind::Isolated);

        handle_native_new_window(app.handle(), &manager, "pop-u", &url);
        sink(
            "pop-u",
            r#"{"v":1,"kind":"popupOpen","url":"https://a.test/x","handle":"h1","activationAgeMs":5}"#,
            Attestation::IsolatedWorld,
        );
        let tab = opened
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the broker opens the tab");
        let tab: serde_json::Value = serde_json::from_str(&tab).unwrap();
        assert_eq!(tab["openerBrowserId"], "pop-u");
        assert_eq!(tab["popupHandle"], "h1");
        assert!(opened.try_recv().is_err(), "one click opened two tabs");
        let offers = offers.lock().unwrap();
        if cfg!(target_os = "windows") {
            assert!(
                offers.is_empty(),
                "the native request raised an offer: {offers:?}"
            );
        } else {
            assert_eq!(offers.len(), 1, "{offers:?}");
            let offer: serde_json::Value = serde_json::from_str(&offers[0]).unwrap();
            assert_eq!(offer["url"], "https://a.test/x");
            assert_eq!(offer["schemeKind"], "web");
        }
        // Every platform: the broker's open settled any offer for the URL, so the slot is free
        // (the UI takes the prompt down on the same open request).
        assert!(
            !manager.take_new_window_offer("pop-u", "https://a.test/x"),
            "the offer outlived the broker's open"
        );
        assert!(
            manager.offer_new_window("pop-u", "https://probe.test/"),
            "pop-u's offer slot is held"
        );
    }

    /// F_links r5 N1: only the page's own window.open (the shim's scripted-open note) gets a
    /// window.opener. An attested native request without a note is a context-menu "open in new
    /// window", shift-click or iframe `_blank` link: no opener, no link, not a popup at creation.
    #[test]
    fn only_a_scripted_native_open_is_created_as_a_popup() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let (sender, opened) = std::sync::mpsc::channel::<String>();
        let sender = StdMutex::new(sender);
        app.listen_any(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
            let _ = sender.lock().unwrap().send(event.payload().to_string());
        });
        let sink = trusted_bridge_sink(app.handle().clone(), Arc::clone(&manager));
        let url: tauri::Url = "https://a.test/ctx".parse().unwrap();
        session(&manager, "pop-s", TrustedBridgeKind::Isolated);
        let open_natively = || {
            manager.record_native_user_initiated("pop-s", url.as_str(), std::time::Instant::now());
            handle_native_new_window(app.handle(), &manager, "pop-s", &url);
            let request: serde_json::Value = serde_json::from_str(
                &opened
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .expect("an attested request opens a tab"),
            )
            .unwrap();
            let tab = request["newBrowserId"].as_str().unwrap().to_string();
            (request["openerBrowserId"].clone(), tab)
        };
        let create = |id: &str| CreateBrowserRequest {
            browser_id: Some(id.into()),
            workspace_id: None,
            worktree_path: None,
            url: url.to_string(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: None,
        };

        let (opener, tab) = open_natively();
        assert_eq!(
            opener,
            serde_json::Value::Null,
            "a context-menu tab got a window.opener"
        );
        assert!(crate::browser::popup::lookup(&tab).is_none());
        assert!(!creation_is_popup(&create(&tab), None));

        // An unattested note (page-world) is never taken as proof of a scripted open.
        sink(
            "pop-s",
            r#"{"v":1,"kind":"scriptedOpen","url":"https://a.test/ctx"}"#,
            Attestation::None,
        );
        let (opener, _) = open_natively();
        assert_eq!(opener, serde_json::Value::Null);

        sink(
            "pop-s",
            r#"{"v":1,"kind":"scriptedOpen","url":"https://a.test/ctx"}"#,
            Attestation::IsolatedWorld,
        );
        let (opener, tab) = open_natively();
        assert_eq!(opener, "pop-s");
        assert_eq!(
            crate::browser::popup::lookup(&tab).map(|link| link.opener_browser_id),
            Some("pop-s".into())
        );
        assert!(creation_is_popup(&create(&tab), None));
        crate::browser::popup::unlink(&tab);
        // One note covers one open.
        let (opener, _) = open_natively();
        assert_eq!(
            opener,
            serde_json::Value::Null,
            "a spent note made a second popup"
        );
    }

    /// F_links r5 N2: when the page closed its handle before the broker could bind it to the
    /// native tab, that tab is closed and its host-made link dropped instead of staying open.
    #[test]
    fn a_handle_closed_before_the_bind_closes_the_native_tab() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let (sender, opened) = std::sync::mpsc::channel::<String>();
        let sender = StdMutex::new(sender);
        app.listen_any(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
            let _ = sender.lock().unwrap().send(event.payload().to_string());
        });
        let (close_sender, closed) = std::sync::mpsc::channel::<String>();
        let close_sender = StdMutex::new(close_sender);
        app.listen_any(
            crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
            move |event| {
                let _ = close_sender
                    .lock()
                    .unwrap()
                    .send(event.payload().to_string());
            },
        );
        let sink = trusted_bridge_sink(app.handle().clone(), Arc::clone(&manager));
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        session(&manager, "pop-c", TrustedBridgeKind::Isolated);
        manager.record_native_user_initiated("pop-c", url.as_str(), std::time::Instant::now());
        sink(
            "pop-c",
            r#"{"v":1,"kind":"scriptedOpen","url":"https://a.test/x"}"#,
            Attestation::IsolatedWorld,
        );
        handle_native_new_window(app.handle(), &manager, "pop-c", &url);
        let request: serde_json::Value = serde_json::from_str(
            &opened
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap(),
        )
        .unwrap();
        let tab = request["newBrowserId"].as_str().unwrap().to_string();
        // The page called handle.close() before its popupOpen reached the host.
        crate::browser::popup::record_pending_close("pop-c", "h1");
        sink(
            "pop-c",
            r#"{"v":1,"kind":"popupOpen","url":"https://a.test/x","handle":"h1","activationAgeMs":5}"#,
            Attestation::IsolatedWorld,
        );
        let close: serde_json::Value = serde_json::from_str(
            &closed
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("the native tab is closed"),
        )
        .unwrap();
        assert_eq!(close["browserId"], tab.as_str());
        assert!(
            crate::browser::popup::lookup(&tab).is_none(),
            "the closed tab kept its host-made link"
        );
        assert!(
            opened.try_recv().is_err(),
            "the broker popupOpen opened a second tab"
        );
        // r6 D2: the tab did not exist yet, so its create is refused when it arrives.
        assert!(
            manager.take_closed_before_create(&tab),
            "the not-yet-created tab was not marked"
        );
    }

    /// F_links r5 N4: a native open request goes only to the window that owns the opener tab,
    /// so a second window (one showing a remote host, say) can neither create nor decline it.
    #[test]
    fn a_native_open_request_reaches_only_the_opener_window() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            let built = tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                .build()
                .unwrap();
            let window = built.as_ref().window();
            let (sender, received) = std::sync::mpsc::channel::<String>();
            let sender = StdMutex::new(sender);
            window.listen(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            });
            (built, received)
        };
        let (_main, main_requests) = window("main");
        let (_second, second_requests) = window("ws-second");
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "pop-w", TrustedBridgeKind::Isolated);
        crate::window_registry::record_owner(app.handle(), "pop-w", "ws-second");
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        manager.record_native_user_initiated("pop-w", url.as_str(), std::time::Instant::now());
        handle_native_new_window(app.handle(), &manager, "pop-w", &url);
        second_requests
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the opener's window gets the request");
        assert!(
            main_requests.try_recv().is_err(),
            "another window got the opener's open request"
        );
    }

    #[test]
    fn a_browser_page_focus_reaches_only_the_owning_window_and_skips_programmatic() {
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let window = |label: &str| {
            let built = tauri::WebviewWindowBuilder::new(&app, label, tauri::WebviewUrl::default())
                .build()
                .unwrap();
            let win = built.as_ref().window();
            let (sender, received) = std::sync::mpsc::channel::<String>();
            let sender = StdMutex::new(sender);
            win.listen(BROWSER_PAGE_FOCUSED_EVENT, move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            });
            (built, received)
        };
        let (_main, main_focuses) = window("main");
        let (_second, second_focuses) = window("ws-second");
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "pane-a", TrustedBridgeKind::Isolated);
        session(&manager, "pane-b", TrustedBridgeKind::Isolated);
        crate::window_registry::record_owner(app.handle(), "pane-a", "ws-second");
        crate::window_registry::record_owner(app.handle(), "pane-b", "ws-second");

        note_user_page_focused(app.handle(), &manager, None, "pane-b");
        let payload = second_focuses
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("owning window gets browser_page_focused");
        assert_eq!(
            serde_json::from_str::<BrowserPageFocusedPayload>(&payload).unwrap(),
            BrowserPageFocusedPayload {
                browser_id: "pane-b".into(),
            }
        );
        assert!(
            main_focuses.try_recv().is_err(),
            "unrelated window must not get browser_page_focused"
        );

        // Repeat focus on the same pane does not spam, and programmatic focus does not bounce.
        note_user_page_focused(app.handle(), &manager, Some("ws-second"), "pane-b");
        assert!(second_focuses.try_recv().is_err());

        manager.begin_programmatic_page_focus(Some("ws-second"), "pane-a", false);
        note_user_page_focused(app.handle(), &manager, Some("ws-second"), "pane-a");
        assert!(second_focuses.try_recv().is_err());
    }

    /// F_links r6 D3: a system-webview opener tab has no recorded owner unless its creation
    /// records one, so its open requests must follow the window hosting its webview, not fall
    /// back to the primary window.
    #[test]
    fn a_webview_opener_routes_to_the_window_hosting_its_webview() {
        let manager = Arc::new(BrowserManager::new());
        let app = tauri::test::mock_builder()
            .manage(crate::window_registry::WindowRegistry::default())
            .manage(Arc::clone(&manager))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let _main = tauri::WebviewWindowBuilder::new(&app, "main", tauri::WebviewUrl::default())
            .build()
            .unwrap();
        let second =
            tauri::WebviewWindowBuilder::new(&app, "ws-second", tauri::WebviewUrl::default())
                .build()
                .unwrap();
        session(&manager, "pop-v", TrustedBridgeKind::Isolated);
        let label = manager.get_state("pop-v").unwrap().webview_label;
        second
            .as_ref()
            .window()
            .add_child(
                tauri::webview::WebviewBuilder::new(label, tauri::WebviewUrl::default()),
                tauri::LogicalPosition::new(0.0, 0.0),
                tauri::LogicalSize::new(10.0, 10.0),
            )
            .unwrap();
        // No record_owner: without the webview lookup this resolves to "main".
        assert_eq!(
            opener_window_label(app.handle(), "pop-v").as_deref(),
            Some("ws-second")
        );
        assert_eq!(
            opener_window_label(app.handle(), "unknown-tab").as_deref(),
            Some("main")
        );
    }

    /// F_links r6 D2: when the page closed its handle before the UI created the native tab, the
    /// create that arrives later is refused, instead of landing as a plain tab.
    #[test]
    fn a_native_tab_closed_before_its_create_is_refused() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        manager.mark_closed_before_create("native-1");
        let request = CreateBrowserRequest {
            browser_id: Some("native-1".into()),
            workspace_id: None,
            worktree_path: None,
            url: "https://a.test/x".into(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: None,
        };
        // The mark is checked before any window or webview work, so the mock runtime suffices.
        let refused = tauri::async_runtime::block_on(create_browser_session_in_window(
            app.handle(),
            &manager,
            request,
            None,
            None,
        ));
        let error = refused.expect_err("a closed-before-create tab must not be created");
        assert!(
            format!("{error:?}").contains("popup closed while creation pending"),
            "{error:?}"
        );
        assert!(
            manager.get_state("native-1").is_err(),
            "the refused create registered a session"
        );
        assert!(
            !manager.take_closed_before_create("native-1"),
            "one mark refuses one create"
        );
    }

    /// F_links r4 item 1: the broker sees an Isolated tab's native web new-window requests only
    /// on Windows. On macOS and Linux it runs in the top frame alone, so iframe `_blank` links
    /// and "open in new window" reach only the native handler, and must still raise the offer.
    #[test]
    fn an_unproven_isolated_web_new_window_is_offered_off_windows_only() {
        assert!(!native_web_offer_allowed(TrustedBridgeKind::Isolated, true));
        assert!(native_web_offer_allowed(TrustedBridgeKind::Isolated, false));
        for windows in [false, true] {
            assert!(native_web_offer_allowed(
                TrustedBridgeKind::Unavailable,
                windows
            ));
        }
    }

    /// F_links r4 item 2: a native open that the popup cap refuses opens no tab, so it must not
    /// leave a claim that binds the broker's popupOpen for the click to a tab that never exists.
    #[test]
    fn a_rate_capped_native_open_leaves_no_claim_or_link() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let opened = capture(&app, BROWSER_OPEN_REQUESTED_EVENT);
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        session(&manager, "pop-cap", TrustedBridgeKind::Isolated);
        let now = std::time::Instant::now();
        for _ in 0..crate::browser::manager::POPUP_RATE_CAP {
            assert!(manager.admit_popup_open("pop-cap", now));
        }
        manager.record_native_user_initiated("pop-cap", url.as_str(), now);
        handle_native_new_window(app.handle(), &manager, "pop-cap", &url);
        assert!(
            opened.lock().unwrap().is_empty(),
            "the capped request opened a tab"
        );
        assert_eq!(
            manager.claim_broker_popup("pop-cap", url.as_str(), std::time::Instant::now()),
            crate::browser::manager::BrokerPopupClaim::Claimed,
            "the capped request left its native claim behind"
        );
    }

    /// F_links r4 item 3: while a remote host owns the window the UI creates no tab for a
    /// native open request, so the host drops the link and claim it made for that tab id.
    #[test]
    fn declining_a_native_popup_drops_its_link_and_claim() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        let (sender, opened) = std::sync::mpsc::channel::<String>();
        let sender = StdMutex::new(sender);
        app.listen_any(BROWSER_OPEN_REQUESTED_EVENT, move |event| {
            let _ = sender.lock().unwrap().send(event.payload().to_string());
        });
        let url: tauri::Url = "https://a.test/x".parse().unwrap();
        session(&manager, "pop-d", TrustedBridgeKind::Isolated);
        manager.record_native_user_initiated("pop-d", url.as_str(), std::time::Instant::now());
        manager.note_scripted_open("pop-d", url.as_str(), std::time::Instant::now());
        handle_native_new_window(app.handle(), &manager, "pop-d", &url);
        let request = opened
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the native request opens the tab");
        let tab = serde_json::from_str::<serde_json::Value>(&request).unwrap()["newBrowserId"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(crate::browser::popup::lookup(&tab).is_some());
        // Until declined, creating that id builds the tab as a popup (window.opener); a plain
        // tab id never does.
        let create = |id: &str| CreateBrowserRequest {
            browser_id: Some(id.into()),
            workspace_id: None,
            worktree_path: None,
            url: "https://a.test/x".into(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: None,
        };
        assert!(creation_is_popup(&create(&tab), None));
        assert!(!creation_is_popup(&create("plain-tab"), None));
        // Another opener cannot drop this tab's link.
        decline_native_popup(&manager, "someone-else", &tab);
        assert!(crate::browser::popup::lookup(&tab).is_some());
        decline_native_popup(&manager, "pop-d", &tab);
        assert!(
            crate::browser::popup::lookup(&tab).is_none(),
            "the link outlived the declined tab"
        );
        assert!(!creation_is_popup(&create(&tab), None));
        assert_eq!(
            manager.claim_broker_popup("pop-d", url.as_str(), std::time::Instant::now()),
            crate::browser::manager::BrokerPopupClaim::Claimed,
            "the claim still binds the broker to the declined tab"
        );
    }

    /// F_links D6: confirming an offer whose link fails validation still frees the tab's one
    /// offer slot, so later offers from that tab are not dropped until it closes.
    #[test]
    fn a_confirm_that_fails_validation_releases_the_offer_slot() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(Arc::new(BrowserManager::new()));
        let manager = Arc::clone(app.state::<Arc<BrowserManager>>().inner());
        session(&manager, "ext-bad", TrustedBridgeKind::Isolated);
        assert!(manager.offer_new_window("ext-bad", "javascript:alert(1)"));
        let result = tauri::async_runtime::block_on(cmd_browser_open_external_scheme(
            app.state(),
            "ext-bad".into(),
            "javascript:alert(1)".into(),
        ));
        assert_eq!(result.unwrap_err().code, IpcErrorCode::BrowserUrlInvalid);
        assert!(
            manager.offer_new_window("ext-bad", "mailto:a@b.test"),
            "the failed confirm kept the slot"
        );
    }

    #[test]
    fn pick_ready_emits_once_per_armed_token_and_finish_requires_consumption() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "pick-1", TrustedBridgeKind::Isolated);
        let picked = capture(&app, BROWSER_ELEMENT_PICKED_EVENT);

        // Nothing armed: denied, nothing emitted, finish has nothing to read.
        let denied = tauri::async_runtime::block_on(dispatch_trusted_action(
            app.handle(),
            &manager,
            "pick-1",
            TrustedAction::PickReady {
                token: "guess".into(),
            },
            Attestation::IsolatedWorld,
        ));
        assert_eq!(denied, Decision::Deny(DENY_PICK_TOKEN));
        let error = require_consumed_pick(&manager, "pick-1").unwrap_err();
        assert_eq!(error.code, IpcErrorCode::ParseError);
        assert_eq!(error.message, "element pick is empty");

        let token = manager.arm_pick_token("pick-1");
        let accepted = tauri::async_runtime::block_on(dispatch_trusted_action(
            app.handle(),
            &manager,
            "pick-1",
            TrustedAction::PickReady {
                token: token.clone(),
            },
            Attestation::IsolatedWorld,
        ));
        assert_eq!(
            accepted,
            Decision::Emit(BridgeEmit::ElementPicked {
                token: token.clone()
            })
        );
        // Replay of the consumed token is denied.
        let replay = tauri::async_runtime::block_on(dispatch_trusted_action(
            app.handle(),
            &manager,
            "pick-1",
            TrustedAction::PickReady {
                token: token.clone(),
            },
            Attestation::IsolatedWorld,
        ));
        assert_eq!(replay, Decision::Deny(DENY_PICK_TOKEN));
        assert_eq!(picked.lock().unwrap().len(), 1);
        assert_eq!(require_consumed_pick(&manager, "pick-1").unwrap(), token);
        assert!(require_consumed_pick(&manager, "pick-1").is_err());
    }

    #[test]
    fn unattested_download_is_emitted_as_needing_confirmation() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "dl-1", TrustedBridgeKind::Unavailable);
        session(&manager, "dl-2", TrustedBridgeKind::Isolated);
        let downloads = capture(&app, BROWSER_DOWNLOAD_REQUESTED_EVENT);
        for (id, attestation) in [
            ("dl-1", Attestation::None),
            ("dl-2", Attestation::IsolatedWorld),
        ] {
            tauri::async_runtime::block_on(dispatch_trusted_action(
                app.handle(),
                &manager,
                id,
                TrustedAction::Download {
                    url: "https://example.com/a.zip".into(),
                },
                attestation,
            ));
        }
        let seen = downloads.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        let first: serde_json::Value = serde_json::from_str(&seen[0]).unwrap();
        let second: serde_json::Value = serde_json::from_str(&seen[1]).unwrap();
        assert_eq!(first["browserId"], "dl-1");
        assert_eq!(first["requiresConfirmation"], true);
        assert_eq!(second["browserId"], "dl-2");
        assert!(second.get("requiresConfirmation").is_none());
    }

    #[test]
    fn self_close_on_a_non_popup_tab_emits_nothing() {
        let _guard = crate::browser::popup::registry_test_lock().blocking_lock();
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "close-1", TrustedBridgeKind::Isolated);
        let closes = capture(&app, crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT);
        let decision = tauri::async_runtime::block_on(dispatch_trusted_action(
            app.handle(),
            &manager,
            "close-1",
            TrustedAction::PopupSelfClose,
            Attestation::IsolatedWorld,
        ));
        assert_eq!(decision, Decision::Deny(DENY_SELF_CLOSE_NOT_POPUP));
        assert!(closes.lock().unwrap().is_empty());

        assert!(crate::browser::popup::link("close-1", "opener-x", "h-1"));
        let decision = tauri::async_runtime::block_on(dispatch_trusted_action(
            app.handle(),
            &manager,
            "close-1",
            TrustedAction::PopupSelfClose,
            Attestation::IsolatedWorld,
        ));
        crate::browser::popup::unlink("close-1");
        assert_eq!(decision, Decision::Emit(BridgeEmit::CloseSelf));
        assert_eq!(closes.lock().unwrap().len(), 1);
    }

    /// F_theme_ui D1: a page's geolocation PERMISSION_DENIED reaches the UI as a typed refusal
    /// on macOS (no location delegate), from any channel, with the requesting frame's origin
    /// (r2 new 3: not the tab's top-level URL); elsewhere the denial is the user's answer to
    /// Ferryx's prompt and nothing is emitted.
    #[test]
    fn geolocation_denial_emits_the_typed_refusal_where_the_os_refused() {
        assert_eq!(
            crate::browser::bridge::parse_envelope(
                r#"{"v":1,"kind":"geolocationDenied","origin":"https://embed.example"}"#
            ),
            Ok(TrustedAction::GeolocationDenied {
                origin: "https://embed.example".into()
            })
        );
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "geo-1", TrustedBridgeKind::Unavailable);
        manager
            .update_url("geo-1", "https://maps.example/place?q=1")
            .unwrap();
        let refusals = capture(
            &app,
            crate::browser::model::BROWSER_PERMISSION_REFUSED_EVENT,
        );
        let decision = tauri::async_runtime::block_on(dispatch_trusted_action(
            app.handle(),
            &manager,
            "geo-1",
            TrustedAction::GeolocationDenied {
                origin: "https://embed.example".into(),
            },
            Attestation::None,
        ));
        let refusals = refusals.lock().unwrap().clone();
        if crate::browser::bridge::geolocation_denial_is_os_refusal() {
            assert_eq!(
                decision,
                Decision::Emit(BridgeEmit::GeolocationRefused {
                    origin: "https://embed.example".into()
                })
            );
            assert_eq!(refusals.len(), 1);
            let payload: serde_json::Value = serde_json::from_str(&refusals[0]).unwrap();
            assert_eq!(
                payload,
                serde_json::json!({
                    "browserId": "geo-1",
                    "origin": "https://embed.example",
                    "kind": "geolocation",
                    "code": "GEOLOCATION_UNAVAILABLE",
                })
            );
        } else {
            assert_eq!(
                decision,
                Decision::Deny(crate::browser::bridge::DENY_GEOLOCATION_ASKED)
            );
            assert!(refusals.is_empty());
        }
    }

    #[test]
    fn sink_rejects_malformed_envelopes_without_dispatching() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        session(&manager, "sink-1", TrustedBridgeKind::Isolated);
        let downloads = capture(&app, BROWSER_DOWNLOAD_REQUESTED_EVENT);
        let sink = trusted_bridge_sink(app.handle().clone(), Arc::clone(&manager));
        sink(
            "sink-1",
            r#"{"v":1,"kind":"download","url":"javascript:alert(1)"}"#,
            Attestation::IsolatedWorld,
        );
        sink("sink-1", "not json", Attestation::IsolatedWorld);
        // Parsing is synchronous and rejected envelopes never spawn a dispatch.
        assert!(downloads.lock().unwrap().is_empty());
    }

    /// n1: a later trusted bridge upgrade (macOS creation callback, Windows CDP leak probe)
    /// must reach the UI, or a toolbar that read pick:false keeps the picker disabled.
    #[test]
    fn trusted_bridge_change_emits_browser_state_with_the_new_kind() {
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        install_browser_state_emitter(app.handle(), &manager);
        let states = capture(&app, BROWSER_STATE_CHANGED_EVENT);

        // Registering at the default kind and re-recording it is not a change.
        session(&manager, "bridge-1", TrustedBridgeKind::Unavailable);
        assert!(states.lock().unwrap().is_empty());

        manager
            .set_trusted_bridge("bridge-1", TrustedBridgeKind::Isolated)
            .unwrap();
        manager
            .set_trusted_bridge("bridge-1", TrustedBridgeKind::Isolated)
            .unwrap();
        let seen = states.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "exactly one emit per kind change: {seen:?}");
        let payload: serde_json::Value = serde_json::from_str(&seen[0]).unwrap();
        assert_eq!(payload["browserId"], "bridge-1");
        assert_eq!(payload["trustedBridge"], "isolated");

        manager
            .set_trusted_bridge("bridge-1", TrustedBridgeKind::Unavailable)
            .unwrap();
        let seen = states.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        let payload: serde_json::Value = serde_json::from_str(&seen[1]).unwrap();
        assert_eq!(payload["trustedBridge"], "unavailable");
    }
}

pub async fn navigate_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    url: &str,
) -> Result<(), IpcError> {
    navigate_browser_session_with_context(
        app,
        manager,
        browser_id,
        url,
        crate::browser::security::BrowserSecurityContext::Local,
    )
    .await
}

/// Navigates a session, validating the URL under `context`; remote executors pass
/// `BrowserSecurityContext::Remote` so local-only schemes (file://) stay denied.
pub async fn navigate_browser_session_with_context<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    url: &str,
    context: crate::browser::security::BrowserSecurityContext,
) -> Result<(), IpcError> {
    // Resolve the webview before recording the navigation: without one, nothing would load,
    // and the session must not be left with a bumped generation and `loading = true`.
    // The URL policy is checked first so a refused URL reports its policy error.
    crate::browser::security::validate_url_with_context(url, context)?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        let state = manager.get_state(browser_id)?;
        let (opening, is_cef_tab) = sample_engine_tab(browser_id);
        let gone = is_engine_tab_gone(&state, is_cef_tab, opening);
        if is_cef_tab || gone || opening {
            let valid_url = manager.update_url_with_context(browser_id, url, context)?;
            emit_session_state(app, &manager.get_state(browser_id)?);
            if gone {
                return reopen_engine_tab(app, manager, browser_id, valid_url).await;
            }
            // A tab whose open still runs goes there once the engine holds it; an open that
            // ended in between left the tab served (or discarded), so the engine is told now.
            if opening && crate::browser::cef_engine::queue_navigation(browser_id, &valid_url) {
                return Ok(());
            }
            if let Err(error) = crate::browser::cef_engine::navigate(browser_id, &valid_url) {
                end_failed_engine_load(app, manager, browser_id, &error.to_string());
                return Err(error.into());
            }
            return Ok(());
        }
    }
    let label = manager.get_webview_label(browser_id)?;
    let webview = app
        .get_webview(&label)
        .ok_or_else(|| BrowserError::WebviewNotFound(label.clone()))?;
    let valid_url = manager.update_url_with_context(browser_id, url, context)?;
    let state = manager.get_state(browser_id)?;

    emit_browser_state(&webview, &state);
    let parsed = valid_url
        .parse()
        .map_err(|error| BrowserError::NavigationFailed(format!("invalid target URL: {error}")))?;
    if let Err(error) = webview.navigate(parsed) {
        let message = error.to_string();
        if let Ok(error_state) = manager.update_navigation_state(
            browser_id,
            None,
            None,
            Some(false),
            None,
            None,
            Some(message.clone()),
        ) {
            emit_browser_state(&webview, &error_state);
        }
        return Err(BrowserError::NavigationFailed(message).into());
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_navigate<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<(), IpcError> {
    let state = manager.get_state(&browser_id)?;
    // The desktop user navigating a tab takes it back from any agent holding it.
    crate::browser::agent::service::desktop_touched(&browser_id);
    // A Chromium-engine tab has no Tauri webview; its engine process takes the navigation.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let has_view = {
        let (opening, is_cef_tab) = sample_engine_tab(&browser_id);
        // A tab its crashed engine gave up on is reopened by the navigation, and one whose open
        // still runs takes it once the engine holds it.
        is_cef_tab
            || opening
            || is_engine_tab_gone(&state, is_cef_tab, opening)
            || app.get_webview(&state.webview_label).is_some()
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let has_view = app.get_webview(&state.webview_label).is_some();
    if !has_view {
        return Err(BrowserError::WebviewNotFound(state.webview_label).into());
    }
    navigate_browser_session(&app, manager.inner(), &browser_id, &url).await
}

pub(crate) fn history_navigation<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    forward: bool,
) -> Result<(), IpcError> {
    // An engine tab has no webview: the engine moves its own history. The dispatch
    // invalidates refs first, since the move loads another document.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(browser_id) {
        let (state, dispatch) = manager.begin_history_dispatch(browser_id, forward)?;
        emit_session_state(app, &state);
        if !dispatch {
            return Ok(());
        }
        if let Err(error) = crate::browser::cef_engine::history(browser_id, forward) {
            if state.loading {
                if let Ok(restored) = manager.cancel_history_navigation(browser_id, forward) {
                    emit_session_state(app, &restored);
                }
            }
            return Err(error.into());
        }
        return Ok(());
    }
    // Resolve the webview before the dispatch records anything, so a missing webview
    // leaves the session's loading state and generation untouched.
    let label = manager.get_webview_label(browser_id)?;
    let webview = app
        .get_webview(&label)
        .ok_or_else(|| BrowserError::WebviewNotFound(label.clone()))?;
    let (state, dispatch) = manager.begin_history_dispatch(browser_id, forward)?;
    emit_browser_state(&webview, &state);

    if !dispatch {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let manager = Arc::clone(manager);
        let browser_id = browser_id.to_string();
        let webview_for_emit = webview.clone();
        webview
            .with_webview(move |platform_webview| unsafe {
                let native: &objc2_web_kit::WKWebView = &*platform_webview.inner().cast();
                let can_navigate = if forward {
                    native.canGoForward()
                } else {
                    native.canGoBack()
                };

                if can_navigate {
                    if forward {
                        let _ = native.goForward();
                    } else {
                        let _ = native.goBack();
                    }
                }

                let next_state = if can_navigate {
                    manager.update_navigation_state(
                        &browser_id,
                        None,
                        None,
                        Some(true),
                        Some(native.canGoBack()),
                        Some(native.canGoForward()),
                        None,
                    )
                } else {
                    manager.cancel_history_navigation(&browser_id, forward)
                };
                if let Ok(next_state) = next_state {
                    emit_browser_state(&webview_for_emit, &next_state);
                }
            })
            .map_err(|error| BrowserError::HistoryFailed(error.to_string()))?;
        Ok(())
    }

    // WebView2 and WebKitGTK move their own history; the engine reports the new flags.
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        let manager = Arc::clone(manager);
        let browser_id = browser_id.to_string();
        let webview_for_emit = webview.clone();
        webview
            .with_webview(move |platform_webview| {
                #[cfg(target_os = "windows")]
                let moved = crate::browser::bridge::windows::history_step(&platform_webview, forward);
                #[cfg(target_os = "linux")]
                let moved: Result<bool, String> =
                    Ok(crate::browser::bridge::linux::history_step(&platform_webview.inner(), forward));
                let next_state = match moved {
                    Ok(true) => return,
                    Ok(false) => manager.cancel_history_navigation(&browser_id, forward),
                    Err(error) => {
                        tracing::warn!(browser_id = %browser_id, %error, "native history move failed");
                        manager.cancel_history_navigation(&browser_id, forward)
                    }
                };
                if let Ok(next_state) = next_state {
                    emit_browser_state(&webview_for_emit, &next_state);
                }
            })
            .map_err(|error| BrowserError::HistoryFailed(error.to_string()))?;
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let script = if forward {
            "history.forward()"
        } else {
            "history.back()"
        };
        if let Err(error) = webview.eval(script) {
            // Only a shadow-vector move (loading) has state to roll back; an
            // engine-only dispatch moved nothing.
            if state.loading {
                if let Ok(restored) = manager.cancel_history_navigation(browser_id, forward) {
                    emit_browser_state(&webview, &restored);
                }
            }
            return Err(BrowserError::HistoryFailed(error.to_string()).into());
        }
        Ok(())
    }
}

#[tauri::command]
pub async fn cmd_browser_go_back<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::agent::service::desktop_touched(&browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(&browser_id) {
        return Ok(crate::browser::cef_engine::history(&browser_id, false)?);
    }
    history_navigation(&app, manager.inner(), &browser_id, false)
}

#[tauri::command]
pub async fn cmd_browser_go_forward<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    crate::browser::agent::service::desktop_touched(&browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(&browser_id) {
        return Ok(crate::browser::cef_engine::history(&browser_id, true)?);
    }
    history_navigation(&app, manager.inner(), &browser_id, true)
}

/// Both cookie-import commands report an unknown target profile and a profile with no open
/// tab with the same code and structured `reason`, so the settings UI handles them once.
fn unsupported_cookie_import_profile(profile_id: &str) -> IpcError {
    IpcError::new(
        IpcErrorCode::BrowserCookieImportFailed,
        format!("unsupported profile: {profile_id}"),
    )
    .with_details(serde_json::json!({ "reason": "no-profile" }))
}

fn no_cookie_import_tab(profile_id: &BrowserProfileId) -> IpcError {
    IpcError::new(
        IpcErrorCode::BrowserCookieImportFailed,
        format!(
            "open a browser tab using the {} profile before importing cookies",
            profile_id.as_str()
        ),
    )
    .with_details(serde_json::json!({ "reason": "no-tab" }))
}

#[tauri::command]
pub async fn cmd_browser_import_cookies<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: ImportBrowserCookiesRequest,
) -> Result<ImportBrowserCookiesResult, IpcError> {
    let profile_id = BrowserProfileId::from_id(&request.profile_id)
        .ok_or_else(|| unsupported_cookie_import_profile(&request.profile_id))?;
    let source = tokio::fs::read_to_string(&request.file_path)
        .await
        .map_err(|error| {
            BrowserError::CookieImport(format!("failed to read cookie file: {error}"))
        })?;
    let cookies = parse_cookie_file(&source)?
        .into_iter()
        .map(cookie_from_imported)
        .collect::<Result<Vec<_>, _>>()?;

    let targets = manager
        .webview_labels_for_profile(&profile_id)
        .into_iter()
        .filter_map(|label| app.get_webview(&label))
        .collect::<Vec<_>>();

    // No fallback to the app's own "main" webview. The user asked to import into a
    // BROWSER profile; with no matching tab open (the common case, since import
    // lives in Settings) falling back would inject every cookie from an arbitrary
    // third-party export file -- unrestricted by domain -- into Ferryx's own
    // privileged webview context, while still reporting success. The empty-target
    // error below is the correct outcome for every profile, Default included.
    if targets.is_empty() {
        return Err(no_cookie_import_tab(&profile_id));
    }

    for target in targets {
        for cookie in &cookies {
            target
                .set_cookie(cookie.clone())
                .map_err(|error| BrowserError::CookieImport(error.to_string()))?;
        }
    }

    Ok(ImportBrowserCookiesResult {
        imported_count: cookies.len(),
    })
}

#[tauri::command]
pub async fn cmd_browser_import_installed_cookies<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: ImportInstalledBrowserCookiesRequest,
) -> Result<ImportInstalledBrowserCookiesResult, IpcError> {
    let profile_id = BrowserProfileId::from_id(&request.profile_id)
        .ok_or_else(|| unsupported_cookie_import_profile(&request.profile_id))?;

    let targets = manager
        .webview_labels_for_profile(&profile_id)
        .into_iter()
        .filter_map(|label| app.get_webview(&label))
        .collect::<Vec<_>>();

    if targets.is_empty() {
        return Err(no_cookie_import_tab(&profile_id));
    }

    let home_dir = app.path().home_dir().map_err(|err| {
        IpcError::new(
            IpcErrorCode::BrowserCookieImportFailed,
            format!("failed to resolve home directory: {err}"),
        )
        .with_details(serde_json::json!({ "reason": "cookie-import-failed" }))
    })?;

    let kind = request.source;
    let source_profile = request.source_profile;

    // The ported importer reads the profile (snapshot copy, Keychain / keyring / DPAPI).
    let read_result = crate::ipc::run_blocking(move || {
        crate::browser::import::installed_cookies::read_installed_browser_cookies(
            kind,
            source_profile.as_deref(),
            Some(&home_dir),
        )
        .map_err(|import_err| {
            IpcError::new(
                IpcErrorCode::BrowserCookieImportFailed,
                import_err.to_string(),
            )
            .with_details(import_err.details())
        })
    })
    .await?;

    let cookies = read_result
        .cookies
        .into_iter()
        .map(cookie_from_imported)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| {
            IpcError::new(
                IpcErrorCode::BrowserCookieImportFailed,
                format!("failed to convert imported cookie: {err}"),
            )
            .with_details(serde_json::json!({ "reason": "cookie-import-failed" }))
        })?;

    for target in targets {
        for cookie in &cookies {
            let cookie_to_set: cookie::Cookie<'static> = cookie.clone();
            target.set_cookie(cookie_to_set).map_err(|error| {
                IpcError::new(IpcErrorCode::BrowserCookieImportFailed, error.to_string())
                    .with_details(serde_json::json!({ "reason": "cookie-import-failed" }))
            })?;
        }
    }

    let skipped_count = read_result.skipped;
    // A profile whose `v10` rows import while the browser refuses its app-bound key returns `Ok`;
    // the named block rides along so the shell can say why the rest were skipped.
    let blocked = installed_cookie_import_block(read_result.blocked);

    Ok(ImportInstalledBrowserCookiesResult {
        imported_count: cookies.len(),
        skipped_count,
        blocked,
    })
}

/// The wire shape of one named block: the failure's wire `reason`, how many rows it cost, and
/// its measured HRESULT when it came from one.
fn installed_cookie_import_block(
    blocked: Option<crate::browser::import::installed_cookies::InstalledCookieImportError>,
) -> Option<InstalledCookieImportBlock> {
    blocked.map(|blocked| InstalledCookieImportBlock {
        reason: blocked.reason.as_str().to_string(),
        skipped_count: blocked.rows.unwrap_or_default(),
        hresult: blocked.hresult.map(|hresult| format!("0x{hresult:08X}")),
    })
}

#[tauri::command]
pub async fn cmd_browser_reload<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    ignore_cache: Option<bool>,
) -> Result<(), IpcError> {
    crate::browser::agent::service::desktop_touched(&browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if reload_engine_tab(
        &app,
        manager.inner(),
        &browser_id,
        ignore_cache.unwrap_or(false),
    )
    .await?
    .is_some()
    {
        return Ok(());
    }
    // Retry on a failed load (refused, DNS, TLS, timeout) loads the address that failed: the
    // engine never committed it, so its own reload would load the previous page again. That is a
    // navigation, which takes no cache flag; `ignore_cache` changes nothing here, because a page
    // the cache could have served fresh would never have reached the network and failed.
    if let Some(url) = manager.failed_load_url(&browser_id)? {
        return navigate_browser_session(&app, manager.inner(), &browser_id, &url).await;
    }
    let state = manager.begin_reload(&browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    emit_browser_state(&webview, &state);
    // A caller that asked to bypass the cache must not be handed cached content, so a hard reload
    // that cannot run on this platform fails here instead of degrading to `webview.reload()`.
    let reload_result: Result<(), IpcError> = if ignore_cache.unwrap_or(false) {
        // Windows issues the cache-bypassing reload over CDP, whose failure arrives later.
        let late_manager = Arc::clone(manager.inner());
        let late_browser_id = browser_id.clone();
        crate::browser::hard_reload::hard_reload(
            &webview,
            Box::new(move |error| {
                tracing::warn!(browser_id = %late_browser_id, %error, "hard reload failed in the engine");
                if let Ok(state) = late_manager.update_navigation_state(
                    &late_browser_id,
                    None,
                    None,
                    Some(false),
                    None,
                    None,
                    Some(format!("hard reload failed: {error}")),
                ) {
                    late_manager.notify_state(&state);
                }
            }),
        )
    } else {
        webview
            .reload()
            .map_err(|error| BrowserError::NavigationFailed(error.to_string()).into())
    };
    if let Err(error) = reload_result {
        if let Ok(error_state) = manager.update_navigation_state(
            &browser_id,
            None,
            None,
            Some(false),
            None,
            None,
            Some(error.message.clone()),
        ) {
            emit_browser_state(&webview, &error_state);
        }
        return Err(error);
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_set_bounds<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    bounds: LogicalRect,
) -> Result<(), IpcError> {
    manager.set_bounds(&browser_id, bounds.clone())?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(&browser_id) {
        if let Some(window) = crate::window_registry::window_for_session(&app, &browser_id) {
            #[cfg(target_os = "linux")]
            if crate::browser::cef_engine::is_offscreen(&browser_id) {
                let visible = manager
                    .get_state(&browser_id)
                    .map(|state| state.visible)
                    .unwrap_or(false);
                place_offscreen_tab(&window, &browser_id, &bounds, visible);
            }
            crate::browser::cef_engine::set_bounds(&browser_id, cef_pane_rect(&window, &bounds));
        }
        return Ok(());
    }
    let state = manager.get_state(&browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    #[cfg(target_os = "linux")]
    {
        let browser_id_clone = browser_id.clone();
        let bounds_clone = bounds.clone();
        app.run_on_main_thread(move || {
            if let Err(e) = crate::browser::linux::implementation::update_child_bounds(
                &browser_id_clone,
                &bounds_clone,
            ) {
                tracing::warn!(browser_id = %browser_id_clone, error = %e, "Failed to update child webview bounds in Linux GTK overlay");
            }
        })
        .map_err(|error| {
            BrowserError::Internal(format!("failed to schedule the Linux overlay bounds update: {error}"))
        })?;
    }

    // The frontend reveals the webview only after this call resolves, so a discarded failure
    // here would show an opaque child at its previous frame over unrelated panes.
    webview
        .set_bounds(tauri::Rect {
            position: tauri::Position::Logical(tauri::LogicalPosition {
                x: bounds.x,
                y: bounds.y,
            }),
            size: tauri::Size::Logical(tauri::LogicalSize {
                width: bounds.width,
                height: bounds.height,
            }),
        })
        .map_err(|error| {
            BrowserError::Internal(format!("failed to set browser webview bounds: {error}"))
        })?;
    Ok(())
}

pub fn set_browser_session_visible<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    visible: bool,
) -> Result<(), IpcError> {
    if visible {
        manager.begin_programmatic_page_focus_for(
            opener_window_label(app, browser_id).as_deref(),
            browser_id,
            std::time::Duration::from_millis(150),
            false,
        );
    }
    manager.set_visible(browser_id, visible)?;
    // A remote viewer's producer parks while the page is hidden; wake it now instead of at its
    // slow re-check, so frames resume the moment the desktop shows the page.
    if let Some(service) = crate::browser::remote_service::get_active_service() {
        service.notify_visibility_changed();
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::set_visible(browser_id, visible) {
        return Ok(());
    }
    let state = manager.get_state(browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    #[cfg(target_os = "linux")]
    {
        let browser_id_clone = browser_id.to_string();
        app.run_on_main_thread(move || {
            if let Err(error) =
                crate::browser::linux::implementation::set_child_visible(&browser_id_clone, visible)
            {
                tracing::warn!(browser_id = %browser_id_clone, %error, visible, "Failed to set child webview visibility in Linux GTK overlay");
            }
        })
        .map_err(|error| {
            BrowserError::Internal(format!("failed to schedule the Linux overlay visibility update: {error}"))
        })?;
    }
    let outcome = if visible {
        webview.show()
    } else {
        webview.hide()
    };
    // A dropped hide is what strands an opaque child webview over the pane that replaced it.
    outcome.map_err(|error| {
        BrowserError::Internal(format!("failed to set browser webview visibility: {error}"))
    })?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_set_visible<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    visible: bool,
) -> Result<(), IpcError> {
    set_browser_session_visible(&app, &manager, &browser_id, visible)
}

/// `#rrggbb` (the app theme's CSS background) as an opaque tauri colour.
pub(crate) fn parse_hex_color(css: &str) -> Option<tauri::window::Color> {
    let hex = css.trim().strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
    Some(tauri::window::Color(
        channel(0)?,
        channel(2)?,
        channel(4)?,
        255,
    ))
}

/// The colour scheme a system webview is told to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebviewColorScheme {
    Dark,
    Light,
    /// Follow the OS: the app theme is "system".
    System,
}

fn webview_color_scheme(
    appearance: &crate::browser::model::BrowserAppearance,
) -> WebviewColorScheme {
    if appearance.system {
        WebviewColorScheme::System
    } else if appearance.dark {
        WebviewColorScheme::Dark
    } else {
        WebviewColorScheme::Light
    }
}

/// The window theme tao is given on Linux, from which it sets GTK prefer-dark. "System" takes
/// the OS scheme (`os_theme`, the portal's color-scheme); `None` would force prefer-dark off.
#[cfg(any(target_os = "linux", test))]
fn gtk_window_theme(
    scheme: WebviewColorScheme,
    os_theme: impl FnOnce() -> Option<tauri::Theme>,
) -> Option<tauri::Theme> {
    match scheme {
        WebviewColorScheme::Dark => Some(tauri::Theme::Dark),
        WebviewColorScheme::Light => Some(tauri::Theme::Light),
        WebviewColorScheme::System => os_theme(),
    }
}

/// The window calls the Linux GTK theme apply makes, so the clear/re-pin sequence is testable.
#[cfg(any(target_os = "linux", test))]
trait GtkThemeTarget {
    /// Sets the window theme; tao turns it into the process-wide GTK prefer-dark setting.
    fn pin_theme(&self, theme: Option<tauri::Theme>);
    /// The window theme, which is the XDG portal's color-scheme while no theme is pinned.
    fn os_theme(&self) -> Option<tauri::Theme>;
}

#[cfg(target_os = "linux")]
impl<R: tauri::Runtime> GtkThemeTarget for tauri::Window<R> {
    fn pin_theme(&self, theme: Option<tauri::Theme>) {
        if let Err(error) = self.set_theme(theme) {
            tracing::debug!(%error, "could not set the GTK colour scheme for browser pages");
        }
    }

    fn os_theme(&self) -> Option<tauri::Theme> {
        self.theme().ok()
    }
}

/// The scheme last handed to GTK on Linux, so a repeated System push does not toggle prefer-dark.
#[cfg(target_os = "linux")]
static LINUX_GTK_SCHEME: Mutex<Option<WebviewColorScheme>> = Mutex::new(None);

/// Hands GTK the scheme for every system-webview page, once per scheme change: WebKitGTK takes
/// `prefers-color-scheme` from GTK's application-wide prefer-dark, so one window sets it for
/// all. tao turns `None` into prefer-dark *off*, so "system" first clears the pin (then the
/// window theme reports the portal's color-scheme, tao's `dbus` feature) and pins that OS
/// scheme; tao's portal listener keeps following later OS changes. Only a repeated System push
/// is skipped: its clear flips prefer-dark off and back, the app webview's `matchMedia` sees the
/// flip and pushes again. Light/Dark always re-pin: a pin flips nothing, and tao's portal
/// listener rewrites prefer-dark on an OS change even under a pin, so the memo cannot prove a
/// pinned scheme is still in force. Returns whether GTK was touched.
#[cfg(any(target_os = "linux", test))]
fn apply_gtk_theme(
    target: &impl GtkThemeTarget,
    last: &Mutex<Option<WebviewColorScheme>>,
    scheme: WebviewColorScheme,
) -> bool {
    let mut last = last.lock();
    if scheme == WebviewColorScheme::System && *last == Some(WebviewColorScheme::System) {
        return false;
    }
    if scheme == WebviewColorScheme::System {
        target.pin_theme(None);
    }
    target.pin_theme(gtk_window_theme(scheme, || target.os_theme()));
    *last = Some(scheme);
    true
}

/// Applies the app's dark/light theme and background to one system-webview tab.
fn apply_webview_appearance<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    appearance: &crate::browser::model::BrowserAppearance,
) {
    let color = appearance.background.as_deref().and_then(parse_hex_color);
    if let Some(color) = color {
        if let Err(error) = webview.set_background_color(Some(color)) {
            tracing::debug!(%error, "could not set the browser webview background");
        }
    }
    let scheme = webview_color_scheme(appearance);
    let result = webview.with_webview(move |platform| {
        #[cfg(target_os = "macos")]
        unsafe {
            use objc2_app_kit::{
                NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua,
                NSAppearanceNameDarkAqua, NSColor,
            };
            let view = platform.inner();
            if view.is_null() {
                return;
            }
            let native: &objc2_web_kit::WKWebView = &*view.cast();
            // nil inherits the window's (and so the OS's) appearance.
            let named = match scheme {
                WebviewColorScheme::Dark => NSAppearance::appearanceNamed(NSAppearanceNameDarkAqua),
                WebviewColorScheme::Light => NSAppearance::appearanceNamed(NSAppearanceNameAqua),
                WebviewColorScheme::System => None,
            };
            native.setAppearance(named.as_deref());
            if let Some(tauri::window::Color(r, g, b, _)) = color {
                let under_page = NSColor::colorWithSRGBRed_green_blue_alpha(
                    f64::from(r) / 255.0,
                    f64::from(g) / 255.0,
                    f64::from(b) / 255.0,
                    1.0,
                );
                native.setUnderPageBackgroundColor(Some(&under_page));
            }
        }
        #[cfg(target_os = "windows")]
        {
            use webview2_com::Microsoft::Web::WebView2::Win32::{
                ICoreWebView2_13, COREWEBVIEW2_PREFERRED_COLOR_SCHEME_AUTO,
                COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
                COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
            };
            use windows::core::Interface;
            // The scheme is profile-wide and the default/private profiles share the app
            // webview's, so "system" must go back to AUTO, never stay pinned.
            let scheme = match scheme {
                WebviewColorScheme::Dark => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
                WebviewColorScheme::Light => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
                WebviewColorScheme::System => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_AUTO,
            };
            let result = (|| -> windows::core::Result<()> {
                let core = unsafe { platform.controller().CoreWebView2()? };
                let profile = unsafe { core.cast::<ICoreWebView2_13>()?.Profile()? };
                unsafe { profile.SetPreferredColorScheme(scheme) }
            })();
            if let Err(error) = result {
                tracing::debug!(%error, "this WebView2 runtime has no preferred colour scheme");
            }
        }
        // Linux: GTK prefer-dark is process-wide, so `cmd_browser_set_appearance` sets it once
        // per push (`apply_gtk_theme`) instead of once per webview.
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let _ = (platform, scheme);
    });
    if let Err(error) = result {
        tracing::debug!(%error, "could not reach the browser webview to set its appearance");
    }
}

/// The app theme changed: every tab, system webview or Chromium engine, follows it.
#[tauri::command]
pub async fn cmd_browser_set_appearance<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    appearance: crate::browser::model::BrowserAppearance,
) -> Result<(), IpcError> {
    manager.set_appearance(appearance.clone());
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    crate::browser::cef_engine::set_engine_appearance(None, &appearance);
    // Reading the portal scheme waits on the main thread's D-Bus call, so it runs off this
    // Tokio worker. Any window will do: the GTK setting it drives is application-wide.
    #[cfg(target_os = "linux")]
    if let Some(window) = app
        .get_window(crate::window_registry::PRIMARY_WINDOW_LABEL)
        .or_else(|| app.windows().into_values().next())
    {
        let scheme = webview_color_scheme(&appearance);
        crate::ipc::run_blocking(move || {
            apply_gtk_theme(&window, &LINUX_GTK_SCHEME, scheme);
            Ok(())
        })
        .await?;
    }
    for session in manager.list_sessions() {
        if session.engine == crate::browser::BrowserEngine::Chromium {
            continue;
        }
        if let Some(webview) = app.get_webview(&session.webview_label) {
            apply_webview_appearance(&webview, &appearance);
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_set_zoom<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    zoom_factor: f64,
) -> Result<f64, IpcError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(&browser_id) {
        let clamped = manager.set_zoom(&browser_id, zoom_factor)?;
        crate::browser::cef_engine::system::set_zoom(&browser_id, clamped)?;
        return Ok(clamped);
    }
    let clamped = manager.set_zoom(&browser_id, zoom_factor)?;
    let state = manager.get_state(&browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    webview.set_zoom(clamped).map_err(|error| {
        BrowserError::Internal(format!("failed to set browser webview zoom: {error}"))
    })?;
    Ok(clamped)
}

pub fn focus_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    address: bool,
) -> Result<(), IpcError> {
    tracing::info!(%browser_id, address, "browser focus request");
    // A Chromium-engine tab has no Tauri webview: its engine focuses the page or Chrome's own
    // address bar. Its window is not shown from here: its pane shows it only while no Ferryx
    // modal, overlay or drag masks it, and a window forced visible would paint over those. The
    // engine keeps a focus for a hidden window until the pane shows it.
    let window_label = opener_window_label(app, browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(browser_id) {
        present_browser_session_window(app, manager, browser_id)?;
        manager.begin_programmatic_page_focus(window_label.as_deref(), browser_id, true);
        crate::browser::cef_engine::focus(browser_id, address)?;
        return Ok(());
    }
    manager.begin_programmatic_page_focus(window_label.as_deref(), browser_id, true);
    set_browser_session_visible(app, manager, browser_id, true)?;
    present_browser_session_window(app, manager, browser_id)?;
    let state = manager.get_state(browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    webview.set_focus().map_err(|error| {
        BrowserError::Internal(format!("failed to focus browser webview: {error}"))
    })?;
    Ok(())
}

/// Selects the tab that owns `browser_id` in the app window.
///
/// Which page view is on screen is the GUI's call: it shows this tab and hides the one it was
/// showing in one handoff. Revealing the tab here as well left both on screen whenever the GUI
/// drew the tab somewhere else (or could not draw it at all).
pub fn switch_to_browser_tab<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) -> Result<(), IpcError> {
    present_browser_session_window(app, manager, browser_id)?;
    app.emit(
        "browser_tab_switch",
        serde_json::json!({ "browserId": browser_id }),
    )
    .map_err(|error| {
        IpcError::new(
            IpcErrorCode::BrowserHostUnavailable,
            format!("failed to ask the GUI to activate the tab: {error}"),
        )
    })
}

/// Raises the app window that hosts `browser_id` and makes it the CLI's most recent tab, without
/// changing which page view is on screen. `browser tab switch` stops here and leaves showing the
/// tab to the GUI, which reveals it in the same handoff that hides the page it was showing.
pub fn present_browser_session_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) -> Result<(), IpcError> {
    record_session_created(browser_id);
    // A Chromium-engine tab has no Tauri webview, so its owner window is raised (the primary
    // window when no owner is known). Refocusing an already focused Ferryx window would only race
    // the engine's own focus request.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(browser_id) {
        if let Some(window) = crate::window_registry::window_for_session(app, browser_id) {
            present_window(&window, false)?;
        }
        return Ok(());
    }
    let state = manager.get_state(browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    // Raise the window that hosts this browser's webview, not a fixed window.
    let host_window = webview.window();
    if crate::window_registry::is_app_window_label(host_window.label()) {
        present_window(&host_window, true)?;
    }
    Ok(())
}

/// Shows and unminimizes a browser's window, and focuses it (`always_focus`, else only when it
/// is not focused yet).
fn present_window<R: tauri::Runtime>(
    window: &tauri::Window<R>,
    always_focus: bool,
) -> Result<(), IpcError> {
    window.show().map_err(|error| {
        BrowserError::Internal(format!("failed to show the browser's window: {error}"))
    })?;
    window.unminimize().map_err(|error| {
        BrowserError::Internal(format!(
            "failed to unminimize the browser's window: {error}"
        ))
    })?;
    let focused = window.is_focused().map_err(|error| {
        BrowserError::Internal(format!(
            "failed to read the browser's window focus: {error}"
        ))
    })?;
    if always_focus || !focused {
        window.set_focus().map_err(|error| {
            BrowserError::Internal(format!("failed to focus the browser's window: {error}"))
        })?;
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_focus<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    address: Option<bool>,
) -> Result<(), IpcError> {
    focus_browser_session(&app, &manager, &browser_id, address.unwrap_or(false))
}

/// Gives OS keyboard focus back to the app's own webview, so a Ferryx input (find bar, address
/// bar) receives typed keys while a page view holds focus: a WebView2/WebKitGTK child webview,
/// a WKWebView, or a Chromium engine window (a child window on Windows and X11, a window of
/// another app on macOS). Focusing a DOM input alone leaves the keys with the page view.
/// `window` is the calling app window; anything else falls back to the focused app window.
pub fn focus_app_webview<R: tauri::Runtime>(
    app: &AppHandle<R>,
    window: tauri::Window<R>,
) -> Result<(), IpcError> {
    let window = Some(window)
        .filter(|window| crate::window_registry::is_app_window_label(window.label()))
        .or_else(|| crate::window_registry::focused_window(app))
        .ok_or_else(|| BrowserError::Internal("no app window to focus".into()))?;
    // An app window's webview carries the window's label.
    let webview = app
        .get_webview(window.label())
        .ok_or_else(|| BrowserError::WebviewNotFound(window.label().to_string()))?;
    // macOS: activates Ferryx again when the engine app took the keyboard.
    window.set_focus().map_err(|error| {
        BrowserError::Internal(format!("failed to focus the app window: {error}"))
    })?;
    // X11: the engine's child window keeps X input focus even while the toplevel is
    // active, so the toplevel takes it back before GTK focuses the webview widget.
    #[cfg(target_os = "linux")]
    if let Some(xid) = crate::browser::cef_engine::parent_xid(&window) {
        window
            .run_on_main_thread(move || crate::browser::cef_engine::take_x_focus(xid))
            .map_err(|error| {
                BrowserError::Internal(format!("failed to schedule X focus: {error}"))
            })?;
    }
    webview.set_focus().map_err(|error| {
        BrowserError::Internal(format!("failed to focus the app webview: {error}"))
    })?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_focus_app<R: tauri::Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
) -> Result<(), IpcError> {
    focus_app_webview(&app, window)
}

/// Windows: activating an app window (Alt+Tab, a title-bar click, a Chromium engine window
/// handing activation back) leaves Win32 keyboard focus on the window frame itself. The app
/// webview is a child window, so typed keys and shortcuts such as Mod+L never reach the UI
/// (maho-win G16 and CI-UI `input_failed`: focus stayed on the Ferryx frame). The focus is
/// forwarded to the app webview; a focused child (the webview, an engine pane) is left alone.
/// tao reports `Focused(true)` only when its own active-and-focused state flips, which most
/// re-activations do not do, so the frame is subclassed for WM_SETFOCUS (the way wry handles
/// its `WRY_WEBVIEW` container). Installing is idempotent; it runs on every app window focus.
#[cfg(target_os = "windows")]
pub fn forward_frame_focus<R: tauri::Runtime>(window: &tauri::Window<R>) {
    let Ok(frame) = window.hwnd() else { return };
    let frame = frame.0;
    // `Window::hwnd` and window events are only served on the UI thread that owns the frame.
    // SAFETY: the subclass procedure is a plain function with no reference data.
    if unsafe {
        frame_focus::SetWindowSubclass(
            frame,
            Some(frame_focus::on_frame_message),
            frame_focus::ID,
            0,
        )
    } == 0
    {
        tracing::warn!("could not subclass the app window frame for keyboard focus");
    }
    frame_focus::forward_if_frame_focused(frame);
}

#[cfg(target_os = "windows")]
mod frame_focus {
    use std::ffi::c_void;

    type Hwnd = *mut c_void;
    const WM_SETFOCUS: u32 = 0x0007;
    /// Subclass id: "fxfo".
    pub const ID: usize = 0x6678_666f;

    #[link(name = "comctl32")]
    unsafe extern "system" {
        pub fn SetWindowSubclass(
            hwnd: Hwnd,
            callback: Option<
                unsafe extern "system" fn(Hwnd, u32, usize, isize, usize, usize) -> isize,
            >,
            id: usize,
            data: usize,
        ) -> i32;
        fn DefSubclassProc(hwnd: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetFocus() -> Hwnd;
        fn SetFocus(hwnd: Hwnd) -> Hwnd;
        fn FindWindowExW(parent: Hwnd, after: Hwnd, class: *const u16, title: *const u16) -> Hwnd;
    }

    pub unsafe extern "system" fn on_frame_message(
        hwnd: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
        _id: usize,
        _data: usize,
    ) -> isize {
        // tao handles WM_SETFOCUS first (its Focused bookkeeping); then the focus moves on.
        let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
        if message == WM_SETFOCUS {
            forward_if_frame_focused(hwnd);
        }
        result
    }

    /// Moves a keyboard focus resting on the frame to the app webview's container, which
    /// (wry's own WM_SETFOCUS handler) hands it on to the WebView2 document.
    pub fn forward_if_frame_focused(frame: Hwnd) {
        // SAFETY: Win32 calls on windows owned by this (UI) thread.
        unsafe {
            if !super::frame_holds_focus(GetFocus() as isize, frame as isize) {
                return;
            }
            let class: Vec<u16> = "WRY_WEBVIEW\0".encode_utf16().collect();
            let container = FindWindowExW(
                frame,
                std::ptr::null_mut(),
                class.as_ptr(),
                std::ptr::null(),
            );
            if container.is_null() {
                tracing::warn!(
                    "the app window has no WRY_WEBVIEW child; its frame keeps the keyboard focus"
                );
                return;
            }
            SetFocus(container);
        }
        tracing::debug!("app window frame took the keyboard focus; moved it to the app webview");
    }
}

/// Whether the keyboard focus sits on the app window frame itself rather than on a child.
#[cfg(any(target_os = "windows", test))]
fn frame_holds_focus(focused: isize, frame: isize) -> bool {
    focused != 0 && focused == frame
}

#[tauri::command]
pub async fn cmd_browser_get_state(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<BrowserState, IpcError> {
    let state = manager.get_state(&browser_id)?;
    Ok(state)
}

#[tauri::command]
pub async fn cmd_browser_find<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    query: String,
    backwards: bool,
) -> Result<BrowserFindResult, IpcError> {
    // Chromium tabs search natively; the count follows as `browser_find_result` events.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(&browser_id) {
        return crate::ipc::browser_system::cef_find(&browser_id, &query, backwards);
    }
    let state = manager.get_state(&browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    if query.trim().is_empty() {
        return Ok(BrowserFindResult {
            match_count: 0,
            found: false,
        });
    }
    let script = browser_find_script(&query, backwards)?;
    let result = eval_webview(webview, script)
        .await
        .map_err(|error| BrowserError::FindFailed(error.to_string()))?;
    Ok(parse_browser_find_callback(&result)?)
}

#[tauri::command]
pub async fn cmd_browser_clear_find<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<(), IpcError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::is_cef_tab(&browser_id) {
        return crate::ipc::browser_system::cef_clear_find(&browser_id);
    }
    let state = manager.get_state(&browser_id)?;
    // Clearing is best-effort: a page that cannot run scripts (about:blank, a page mid-navigation)
    // has no find highlight to clear, so closing the find bar must not report a failure.
    let Some(webview) = app.get_webview(&state.webview_label) else {
        return Ok(());
    };
    if let Err(error) = eval_webview(webview, BROWSER_CLEAR_FIND_SCRIPT.to_string()).await {
        tracing::debug!(browser_id = %browser_id, %error, "find highlight was not cleared");
    }
    Ok(())
}

/// Now Playing: play, pause, toggle, mute, unmute, seek, previous or next the tab's dominant media
/// element. Runs through the same page-script path the other browser commands use, for both
/// engines. `position_ms` is only read for `seek` and is clamped by the script builder.
#[tauri::command]
pub async fn cmd_browser_media_control<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    action: String,
    position_ms: Option<u64>,
) -> Result<BrowserMediaControlResult, IpcError> {
    let action = MediaControlAction::parse(&action).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!(
                "unknown media action `{action}`: expected one of play, pause, toggle, mute, unmute, seek, previous, next"
            ),
        )
    })?;
    // A seek target is required for a seek and meaningless for anything else; a caller that
    // omits it would otherwise silently jump to the start of the track.
    let position_ms = match (action, position_ms) {
        (MediaControlAction::Seek, Some(position_ms)) => Some(position_ms),
        (MediaControlAction::Seek, None) => {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "a seek needs a positionMs target".to_string(),
            ))
        }
        (_, _) => None,
    };
    // Fail before touching the page when the tab is gone.
    manager.get_state(&browser_id)?;
    let script = browser_media_control_script_at(action, position_ms.unwrap_or(0));
    let (result, _truncated) =
        eval_browser_session(&app, manager.inner(), &browser_id, &script).await?;
    let applied = result
        .as_deref()
        .map(crate::browser::picker::unwrap_eval_json)
        .and_then(|payload| serde_json::from_str::<BrowserMediaControlResult>(&payload).ok())
        .unwrap_or_else(|| BrowserMediaControlResult {
            action: action.as_str().to_string(),
            applied: false,
            playing: false,
            muted: false,
            has_media: false,
            reason: Some("the page reported no media outcome".to_string()),
        });
    Ok(applied)
}

#[tauri::command]
pub async fn cmd_browser_download(url: String, file_path: String) -> Result<(), IpcError> {
    download_url_to_path(&url, std::path::Path::new(&file_path)).await?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_download_with_cookies<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserDownloadRequest,
) -> Result<crate::browser::download::DownloadRecord, IpcError> {
    browser_download_with_session(&app, manager.inner(), request).await
}

/// Builds a `Cookie:` header value from the cookies the webview itself would send
/// to the download URL.
///
/// Pure so the contract is unit-testable: every cookie the cookie store returned is
/// included, whatever its attributes say. That matters because the login session
/// cookie is normally `HttpOnly`, which the previous `document.cookie` read could
/// never see while it did send the current page's cookies to a different origin.
pub(crate) fn cookie_header_from_cookies(
    cookies: &[tauri::webview::Cookie<'static>],
) -> Option<String> {
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|cookie| !cookie.name().trim().is_empty())
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect();
    if pairs.is_empty() {
        None
    } else {
        Some(pairs.join("; "))
    }
}

/// The cookies a system-webview tab's store holds for `url`, `HttpOnly` ones included.
/// Blocks on the main thread, so callers run it through `run_blocking`.
///
/// On macOS wry's `cookies_for_url` compares a cookie's domain with `url.domain()`, which is
/// `None` for an IP host such as `127.0.0.1`, so nothing is listed there. The whole store is
/// read and matched by `cookie_matches_url` instead. WebKitGTK and WebView2 ask the engine for
/// the URL.
fn webview_cookies_for_url<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    url: tauri::Url,
) -> tauri::Result<Vec<cookie::Cookie<'static>>> {
    #[cfg(target_os = "macos")]
    {
        let cookies = webview.cookies()?;
        Ok(cookies
            .into_iter()
            .filter(|cookie| cookie_matches_url(cookie, &url))
            .collect())
    }
    #[cfg(not(target_os = "macos"))]
    {
        webview.cookies_for_url(url)
    }
}

/// Whether `cookie` from the WebKit store goes to `url`: its domain is the URL's host (an IP
/// host only the same address), its path path-matches (RFC 6265 5.1.4), and a `Secure`
/// cookie goes only to https or a loopback host.
///
/// The host must be equal, as in wry's own filter. A `Domain=example.com` cookie also belongs
/// on `app.example.com`, but the store's leading dot that tells it from a host-only cookie is
/// gone once wry converts it (`cookie::Cookie::domain` strips it), and a host-only cookie must
/// never reach a subdomain, so a parent-domain cookie is left out on a subdomain.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn cookie_matches_url(cookie: &cookie::Cookie<'_>, url: &tauri::Url) -> bool {
    use std::net::IpAddr;
    let Some(domain) = cookie.domain() else {
        return false;
    };
    let domain = domain
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let (host_matches, loopback) = match url.host() {
        Some(url::Host::Domain(host)) => {
            // `example.com.` is the same host as `example.com` to a browser's cookie jar.
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            (
                host == domain,
                host == "localhost" || host.ends_with(".localhost"),
            )
        }
        Some(url::Host::Ipv4(ip)) => (
            domain.parse::<IpAddr>().ok() == Some(IpAddr::V4(ip)),
            ip.is_loopback(),
        ),
        Some(url::Host::Ipv6(ip)) => (
            domain.parse::<IpAddr>().ok() == Some(IpAddr::V6(ip)),
            ip.is_loopback(),
        ),
        None => (false, false),
    };
    if !host_matches {
        return false;
    }
    let path = cookie
        .path()
        .filter(|path| path.starts_with('/'))
        .unwrap_or("/");
    let request_path = url.path();
    let path_matches = request_path == path
        || request_path
            .strip_prefix(path)
            .is_some_and(|rest| path.ends_with('/') || rest.starts_with('/'));
    path_matches && (!cookie.secure().unwrap_or(false) || url.scheme() == "https" || loopback)
}

/// Resolves the `Cookie` header for one download request.
///
/// An explicit `request.cookies` override always wins. Otherwise the cookies come
/// from the webview's own cookie store for the download URL, which is exactly the
/// set the webview would send: `HttpOnly` included, and never the current page's
/// cookies replayed to a different origin. This stays on the async path because
/// tauri documents that the cookie APIs deadlock on Windows when they are called
/// from a synchronous command. The getter blocks until the main thread replies (and
/// panics if the webview closed first), so it runs on a blocking thread where that
/// panic surfaces as an internal error instead of tearing down an async worker.
async fn download_cookie_header<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    request: &BrowserDownloadRequest,
) -> Result<Option<String>, IpcError> {
    if let Some(cookies) = request.cookies.as_ref() {
        return Ok(Some(cookies.clone()));
    }
    let Some(browser_id) = request.browser_id.as_ref() else {
        return Ok(None);
    };
    let state = manager.get_state(browser_id)?;
    let url = tauri::Url::parse(request.url.trim()).map_err(|error| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("invalid download url `{}`: {error}", request.url),
        )
    })?;
    // A Chromium tab's jar is the engine's: the cookies it would send to this URL.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        let cookies = crate::browser::agent::cef_backend::cookies(browser_id, &[url.to_string()])
            .await
            .map_err(|error| {
                IpcError::new(
                    IpcErrorCode::BrowserDownloadFailed,
                    format!(
                        "failed to read session cookies for {}: {error}",
                        request.url
                    ),
                )
            })?;
        return Ok(cookie_header_from_cookies(&cookies));
    }
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    let request_url = request.url.clone();
    let cookies = crate::ipc::run_blocking(move || {
        webview_cookies_for_url(&webview, url).map_err(|error| {
            IpcError::new(
                IpcErrorCode::BrowserDownloadFailed,
                format!("failed to read session cookies for {request_url}: {error}"),
            )
        })
    })
    .await?;
    Ok(cookie_header_from_cookies(&cookies))
}

pub async fn browser_download_with_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    request: BrowserDownloadRequest,
) -> Result<crate::browser::download::DownloadRecord, IpcError> {
    // The id is chosen here so a failure can be checked against the registry afterwards.
    let download_id = uuid::Uuid::new_v4().to_string();
    let cookie_header = download_cookie_header(app, manager, &request)
        .await
        .map_err(|error| with_download_registration(error, &download_id))?;
    download_with_registration_signal(&request, cookie_header.as_deref(), &download_id).await
}

/// Runs one registry download under `download_id`; every error says whether a record exists.
pub(crate) async fn download_with_registration_signal(
    request: &BrowserDownloadRequest,
    cookie_header: Option<&str>,
    download_id: &str,
) -> Result<crate::browser::download::DownloadRecord, IpcError> {
    crate::browser::download::download_url_with_cookies(
        &request.url,
        std::path::Path::new(&request.file_path),
        cookie_header,
        Some(download_id),
        request.browser_id.as_deref(),
    )
    .await
    .map_err(|error| with_download_registration(error.into(), download_id))?;

    crate::browser::download::get_download(download_id).ok_or_else(|| {
        with_download_registration(
            IpcError::new(
                IpcErrorCode::BrowserDownloadFailed,
                "Download registered but missing from registry",
            ),
            download_id,
        )
    })
}

/// Tells the UI whether the failed download left a registry record (shown on the downloads
/// shelf) or failed before one existed (so the offer row must keep it with Retry). Read from
/// the registry itself, so the answer stays true whichever step failed.
pub(crate) fn with_download_registration(error: IpcError, download_id: &str) -> IpcError {
    let details = if crate::browser::download::get_download(download_id).is_some() {
        serde_json::json!({ "downloadRegistered": true, "downloadId": download_id })
    } else {
        serde_json::json!({ "downloadRegistered": false })
    };
    error.with_details(details)
}

#[tauri::command]
pub async fn cmd_browser_download_list(
) -> Result<Vec<crate::browser::download::DownloadRecord>, IpcError> {
    Ok(crate::browser::download::list_downloads())
}

#[tauri::command]
pub async fn cmd_browser_download_cancel(download_id: String) -> Result<bool, IpcError> {
    Ok(crate::browser::download::cancel_download(&download_id))
}

#[tauri::command]
pub async fn cmd_browser_handle_dialog<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserDialogHandleRequest,
) -> Result<BrowserDialogEntry, IpcError> {
    crate::browser::agent::service::desktop_touched(&request.browser_id);
    browser_handle_dialog(&app, manager.inner(), request).await
}

pub async fn browser_handle_dialog<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    request: BrowserDialogHandleRequest,
) -> Result<BrowserDialogEntry, IpcError> {
    // A Chromium tab answers page dialogs itself until the capture is armed; arming here lets a
    // respond reach its dialog log, the same log `browser_get_dialogs` drains.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(&request.browser_id) {
        crate::browser::agent::cef_backend::arm_dialogs(&request.browser_id).await?;
    }
    let script = crate::browser::guest::build_dialog_handle_script(
        &request.action,
        request.prompt_text.as_deref(),
    );
    let result =
        crate::browser::agent::page::eval(app, manager, &request.browser_id, script).await?;
    let unquoted: String = serde_json::from_str(&result).unwrap_or(result);
    let parsed: serde_json::Value = serde_json::from_str(&unquoted).map_err(|e| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("invalid dialog response from webview: {e}"),
        )
    })?;

    if let Some(err) = parsed.get("error").and_then(|v| v.as_str()) {
        if err == "no_active_dialog" {
            return Err(IpcError::new(
                IpcErrorCode::BrowserDialogNotFound,
                "No active browser dialog to handle",
            ));
        }
        return Err(IpcError::new(
            IpcErrorCode::InternalError,
            format!("dialog handling failed: {err}"),
        ));
    }

    if let Some(dialog_val) = parsed.get("dialog") {
        let entry: BrowserDialogEntry =
            serde_json::from_value(dialog_val.clone()).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("failed to parse handled dialog entry: {e}"),
                )
            })?;
        return Ok(entry);
    }

    Err(IpcError::new(
        IpcErrorCode::BrowserDialogNotFound,
        "No active browser dialog to handle",
    ))
}

pub async fn browser_get_dialogs<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) -> Result<Vec<BrowserDialogEntry>, IpcError> {
    // Both engines keep the same dialog log (a Chromium tab once a policy armed its capture).
    let script = crate::browser::guest::build_dialog_drain_script();
    let result = crate::browser::agent::page::eval(app, manager, browser_id, script).await?;
    let entries = crate::browser::guest::parse_dialog_drain_result(&result).map_err(|e| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("failed to parse dialog history: {e}"),
        )
    })?;
    Ok(entries)
}

#[tauri::command]
pub async fn cmd_browser_get_dialogs<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<Vec<BrowserDialogEntry>, IpcError> {
    browser_get_dialogs(&app, manager.inner(), &browser_id).await
}

/// Runs one step of the app's on-device page translation (`ui/src/lib/browserPageTranslation.ts`)
/// in the tab's main frame, on either engine, without focusing the tab. The script answers
/// synchronously with the page's translation state as JSON text.
#[tauri::command]
pub async fn cmd_browser_page_translate<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    script: String,
) -> Result<serde_json::Value, IpcError> {
    let raw = crate::browser::agent::page::eval(&app, manager.inner(), &browser_id, script).await?;
    let text: String = serde_json::from_str(&raw).unwrap_or(raw);
    serde_json::from_str(&text).map_err(|e| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("invalid page translation state from webview: {e}"),
        )
    })
}

pub async fn browser_set_dialog_policy<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    policy: &str,
) -> Result<(), IpcError> {
    // A Chromium tab shows page dialogs itself until a policy installs the capture; the engine
    // keeps the policy for the tab's later documents.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        crate::browser::agent::cef_backend::set_dialog_policy(browser_id, policy).await?;
        return Ok(());
    }
    let script = crate::browser::guest::build_dialog_policy_script(policy);
    crate::browser::agent::page::eval(app, manager, browser_id, script.clone()).await?;
    // Later documents read the policy at document start, so a dialog a page opens while it is
    // still loading follows it too. Only the engine's own answer counts: when it did not add the
    // script (or never answered), the policy is applied again after each load instead.
    let label = manager.get_webview_label(browser_id)?;
    let webview = app
        .get_webview(&label)
        .ok_or(BrowserError::WebviewNotFound(label))?;
    let at_document_start = match crate::browser::bridge::add_page_document_start_script(
        &webview, script,
    )
    .await
    {
        Ok(()) => true,
        Err(error) => {
            tracing::debug!(%browser_id, %error, "the dialog policy is applied after each load instead");
            false
        }
    };
    remember_webview_dialog_policy(browser_id, policy, at_document_start);
    Ok(())
}

/// The dialog policy an agent set on each system-webview tab, by browser id, and whether the
/// tab's later documents already read it at document start.
static WEBVIEW_DIALOG_POLICIES: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, (String, bool)>>,
> = std::sync::LazyLock::new(Default::default);

/// The dialog each system-webview tab's page shows unanswered, as `(type, message)`, by webview
/// label (an evaluation only knows its webview). The guest bridge reports it around the native
/// call of its `passthrough` branch.
static WEBVIEW_OPEN_DIALOGS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<String, (String, String)>>,
> = std::sync::LazyLock::new(Default::default);

/// Keeps a system-webview tab's policy for its later documents. Each one starts with the guest
/// bridge's `passthrough`; the policy's document-start script then sets it before page script
/// runs, or, where the target could not add one, the page-load hook applies
/// [`webview_dialog_policy_script`].
fn remember_webview_dialog_policy(browser_id: &str, policy: &str, at_document_start: bool) {
    WEBVIEW_DIALOG_POLICIES.lock().insert(
        browser_id.to_string(),
        (policy.to_string(), at_document_start),
    );
}

/// The script that applies a system-webview tab's dialog policy to a document that just
/// loaded; `None` while no agent set one, or when the document already read it at its start.
pub(crate) fn webview_dialog_policy_script(browser_id: &str) -> Option<String> {
    let (policy, at_document_start) = WEBVIEW_DIALOG_POLICIES.lock().get(browser_id).cloned()?;
    (!at_document_start).then(|| crate::browser::guest::build_dialog_policy_script(&policy))
}

/// Records a system-webview page's dialog opening (`Some`) or closing (`None`).
fn note_webview_dialog(webview_label: &str, dialog: Option<(String, String)>) {
    let mut open = WEBVIEW_OPEN_DIALOGS.lock();
    match dialog {
        Some(dialog) => open.insert(webview_label.to_string(), dialog),
        None => open.remove(webview_label),
    };
}

/// A closed tab's dialog policy and open dialog go with it.
fn forget_webview_dialogs(browser_id: &str, webview_label: &str) {
    WEBVIEW_DIALOG_POLICIES.lock().remove(browser_id);
    WEBVIEW_OPEN_DIALOGS.lock().remove(webview_label);
}

/// A navigation that starts replaces the document whose dialog was recorded, even when its
/// closed report never arrived. A finished load does not clear it: the new document may have
/// opened a dialog while it was still loading, and that dialog is still showing.
pub(crate) fn clear_webview_open_dialog(webview_label: &str) {
    WEBVIEW_OPEN_DIALOGS.lock().remove(webview_label);
}

/// The failure of a system-webview evaluation that got no answer in time: a dialog the page
/// still shows blocks its script, so that is named instead of a bare timeout.
fn webview_timed_out(webview_label: &str) -> BrowserError {
    match WEBVIEW_OPEN_DIALOGS.lock().get(webview_label).cloned() {
        Some((kind, message)) => BrowserError::DialogBlocking { kind, message },
        None => BrowserError::AutomationFailed("webview evaluation timed out".into()),
    }
}

#[cfg(test)]
mod webview_dialog_tests {
    use super::*;

    /// r4 M / r5: a policy set on a system-webview tab is kept for each new document: read at
    /// document start where the target can add a script there, else applied again after each
    /// load. A closed tab forgets it.
    #[test]
    fn a_webview_dialog_policy_is_applied_to_every_new_document_until_the_tab_closes() {
        assert_eq!(
            webview_dialog_policy_script("wv-policy"),
            None,
            "no policy, nothing applied"
        );
        remember_webview_dialog_policy("wv-policy", "auto-accept", false);
        remember_webview_dialog_policy("wv-policy", "auto-dismiss", false);
        assert_eq!(
            webview_dialog_policy_script("wv-policy"),
            Some(crate::browser::guest::build_dialog_policy_script(
                "auto-dismiss"
            ))
        );
        // A document that read the policy at its start needs nothing after the load.
        remember_webview_dialog_policy("wv-policy", "auto-dismiss", true);
        assert_eq!(webview_dialog_policy_script("wv-policy"), None);
        remember_webview_dialog_policy("wv-policy", "auto-dismiss", false);
        forget_webview_dialogs("wv-policy", "browser-wv-policy");
        assert_eq!(webview_dialog_policy_script("wv-policy"), None);
    }

    /// The body of `fn <name>` in `source`, up to the next top-level item.
    fn fn_body<'a>(source: &'a str, signature: &str) -> &'a str {
        let start = source
            .find(signature)
            .unwrap_or_else(|| panic!("missing {signature}"));
        let rest = &source[start..];
        &rest[..rest.find("\n}\n").unwrap_or(rest.len())]
    }

    /// Retry on a load-error panel reloads through these commands: each must load the failed
    /// address (`failed_load_url`) before falling back to the engine reload of the committed page.
    #[test]
    fn reload_after_a_failed_load_loads_the_failed_address() {
        let browser = include_str!("browser.rs").replace("\r\n", "\n");
        let cli = include_str!("browser_cli.rs").replace("\r\n", "\n");
        let remote_reload = &browser[browser
            .find("\"reload\" => {")
            .expect("remote executor reload arm")..];
        for (name, body) in [
            (
                "cmd_browser_reload",
                fn_body(&browser, "pub async fn cmd_browser_reload<"),
            ),
            (
                "reload_browser_session",
                fn_body(&cli, "async fn reload_browser_session<"),
            ),
            ("remote executor reload", remote_reload),
        ] {
            let retry = body
                .find("failed_load_url(")
                .unwrap_or_else(|| panic!("{name} must load the failed address"));
            let reload = body
                .find("begin_reload(")
                .unwrap_or_else(|| panic!("{name} must still reload"));
            assert!(
                retry < reload,
                "{name}: the failed address is checked before the engine reload"
            );
            assert!(
                body[retry..reload].contains("navigate_browser_session"),
                "{name} navigates to it"
            );
        }
    }

    /// r5 / r6: each call that keeps a webview policy for later documents, and each that drops a
    /// replaced document's dialog, is in place, and a finished load keeps a dialog the new
    /// document opened while loading. Deleting or moving any one of them fails here.
    #[test]
    fn the_webview_policy_and_dialog_call_sites_are_in_place() {
        let browser = include_str!("browser.rs").replace("\r\n", "\n");
        let system = include_str!("browser_system.rs").replace("\r\n", "\n");
        // rustfmt may break a call across lines and add a trailing comma to its arguments, so the
        // calls are compared without whitespace or trailing commas.
        let squash = |text: &str| {
            text.split_whitespace()
                .collect::<String>()
                .replace(",)", ")")
        };
        let set = squash(fn_body(&browser, "pub async fn browser_set_dialog_policy<"));
        for call in [
            "crate::browser::bridge::add_page_document_start_script(&webview, script).await",
            "remember_webview_dialog_policy(browser_id, policy, at_document_start);",
        ] {
            assert!(
                set.contains(&squash(call)),
                "browser_set_dialog_policy must run: {call}"
            );
        }
        let loaded = fn_body(&system, "pub fn on_webview_page_loaded<");
        for call in [
            "let policy = crate::ipc::browser::webview_dialog_policy_script(browser_id);",
            "crate::ipc::browser::eval_browser_session(&app, &manager, &browser_id, &script)",
        ] {
            assert!(
                loaded.contains(call),
                "on_webview_page_loaded must run: {call}"
            );
        }
        assert!(
            !loaded.contains("clear_webview_open_dialog"),
            "a finished load must keep a dialog opened during load"
        );
        let page_load = &browser[browser
            .find(".on_page_load(move |webview, payload| {")
            .unwrap()..];
        let page_load = &page_load[..page_load.find(".on_document_title_changed(").unwrap()];
        assert_eq!(
            page_load.matches("clear_webview_open_dialog(").count(),
            1,
            "one clear, on Started only"
        );
        let started = &page_load[page_load
            .find("if !loading {")
            .expect("the finished-load branch")..];
        let (finished, started) =
            started.split_at(started.find("} else {").expect("the Started branch"));
        assert!(
            !finished.contains("clear_webview_open_dialog("),
            "not on a finished load"
        );
        assert!(
            started.contains("clear_webview_open_dialog(webview.label());"),
            "a starting navigation drops the dialog"
        );
        assert!(page_load.contains("crate::ipc::browser_system::on_webview_page_loaded("));
        let close = fn_body(&browser, "pub async fn close_browser_session<");
        assert!(close.contains("forget_webview_dialogs(browser_id, &session.webview_label);"));
    }

    /// r5: a document replaced by a navigation takes its recorded dialog with it, even when its
    /// closed report never arrived.
    #[test]
    fn a_new_document_drops_the_old_documents_dialog() {
        let label = "browser-wv-navigated";
        note_webview_dialog(label, Some(("alert".into(), "Saved".into())));
        assert!(matches!(
            webview_timed_out(label),
            BrowserError::DialogBlocking { .. }
        ));
        clear_webview_open_dialog(label);
        assert_eq!(
            webview_timed_out(label),
            BrowserError::AutomationFailed("webview evaluation timed out".into())
        );
    }

    /// r4 L: the guest bridge's dialog report turns a webview evaluation timeout into
    /// BROWSER_DIALOG_BLOCKING with the dialog's type and text, until the dialog closes.
    #[test]
    fn a_webview_evaluation_blocked_by_an_open_dialog_says_so() {
        let label = "browser-wv-blocked";
        assert_eq!(
            webview_timed_out(label),
            BrowserError::AutomationFailed("webview evaluation timed out".into())
        );
        let opened = crate::browser::guest::parse_dialog_envelope(
            r#"{"v":1,"kind":"dialog","open":true,"type":"prompt","message":"Your name?"}"#,
        )
        .expect("a dialog envelope");
        note_webview_dialog(label, opened);
        let error = IpcError::from(webview_timed_out(label));
        assert_eq!(
            serde_json::to_value(&error.code).unwrap(),
            "BROWSER_DIALOG_BLOCKING"
        );
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "type": "prompt", "message": "Your name?" }))
        );
        let closed =
            crate::browser::guest::parse_dialog_envelope(r#"{"v":1,"kind":"dialog","open":false}"#)
                .expect("a dialog envelope");
        note_webview_dialog(label, closed);
        assert_eq!(
            webview_timed_out(label),
            BrowserError::AutomationFailed("webview evaluation timed out".into())
        );
        // Anything else is no dialog report.
        for raw in [
            r#"{"v":1,"kind":"dialog","open":true,"type":"script","message":"x"}"#,
            r#"{"v":1,"kind":"media","report":{"title":"dialog"}}"#,
            r#"{"v":2,"kind":"dialog","open":false}"#,
        ] {
            assert_eq!(
                crate::browser::guest::parse_dialog_envelope(raw),
                None,
                "{raw}"
            );
        }
    }
}

/// Starts dialog capture in a Chromium tab the first time an agent drives it (CLI, MCP, pipe
/// or a remote command), so a dialog the page opens while the agent works is recorded and can
/// be answered. Capture starts in `passthrough`: the person still answers the page's dialogs
/// until an agent sets a policy, so arming never changes what they see. Arming happens once per
/// tab (`cef_backend` keeps the record); one that fails, for example while the engine is still
/// creating the tab, never fails the command and is retried only after a per-tab backoff, so
/// a broken engine does not delay every command by a DevTools timeout.
pub(crate) async fn arm_agent_dialogs(browser_id: &str) {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        if let Err(error) =
            crate::browser::agent::cef_backend::arm_dialogs_for_agent(browser_id).await
        {
            tracing::warn!(%browser_id, %error, "dialog capture not armed for the agent command");
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let _ = browser_id;
}

#[tauri::command]
pub async fn cmd_browser_set_dialog_policy<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserDialogPolicyRequest,
) -> Result<(), IpcError> {
    crate::browser::agent::service::desktop_touched(&request.browser_id);
    browser_set_dialog_policy(&app, manager.inner(), &request.browser_id, &request.policy).await
}
#[tauri::command]
pub async fn cmd_browser_automation_snapshot<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<BrowserAutomationSnapshot, IpcError> {
    browser_automation_snapshot(app, manager.inner(), browser_id).await
}

pub async fn browser_automation_snapshot<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: String,
) -> Result<BrowserAutomationSnapshot, IpcError> {
    use crate::browser::agent::{observe, page, redact};
    let state = manager.get_state(&browser_id)?;
    // Both engines run observe.js: a Chromium engine tab in an isolated world over its
    // DevTools API, a system webview tab directly.
    let isolated = page::agent_world_isolated(&browser_id);
    let raw = page::eval_agent(
        &app,
        manager,
        &browser_id,
        observe::observe_script(isolated),
    )
    .await?;
    let mut observation = observe::parse_observation(&raw)?;
    let frames = page::complete_frames(&browser_id, &mut observation, None).await;
    // The record is bound to the generation read before the observe: a navigation in between
    // makes it stale instead of pairing refs with the next document.
    manager.record_observed_refs(
        &browser_id,
        state.generation,
        observation
            .elements
            .iter()
            .map(|element| (element.reference.clone(), element.fingerprint()))
            .collect(),
    )?;

    Ok(BrowserAutomationSnapshot {
        browser_id,
        generation: state.generation,
        // What an agent observes never carries credentials the page shows or the URL holds.
        url: redact::redact_url(&observation.url),
        title: redact::redact_text(&observation.title).into_owned(),
        elements: observation
            .elements
            .into_iter()
            .map(|element| {
                let mut element = element.into_element();
                element.name = redact::redact_text(&element.name).into_owned();
                element
            })
            .collect(),
        truncated: observation.truncated,
        frames: frames
            .into_iter()
            .map(|mut frame| {
                frame.title = redact::redact_text(&frame.title).into_owned();
                frame.src = redact::redact_url(&frame.src);
                frame
            })
            .collect(),
        isolated,
    })
}

#[tauri::command]
pub async fn cmd_browser_automation_act<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    request: BrowserAutomationRequest,
) -> Result<crate::browser::model::BrowserActOutcome, IpcError> {
    crate::browser::agent::service::desktop_touched(&request.browser_id);
    browser_automation_act(app, manager.inner(), request).await
}

pub async fn browser_automation_act<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: BrowserAutomationRequest,
) -> Result<crate::browser::model::BrowserActOutcome, IpcError> {
    use crate::browser::agent::{observe, page};
    let isolated = page::agent_world_isolated(&request.browser_id);
    // A postcondition is checked for shape before anything is dispatched.
    let postcondition = request
        .postcondition
        .as_ref()
        .map(|condition| observe::postcondition_script(condition, isolated))
        .transpose()?;
    // The ref must come from this generation's observe (checked before the page is touched);
    // the page then checks the node is the one it named, still attached and unchanged.
    let expect = observe::action_reference(&request.action)
        .map(|reference| manager.observed_ref(&request.browser_id, request.generation, reference))
        .transpose()?;
    // A drag names up to two refs, each held to this generation's observe like any other.
    let drag = match &request.action {
        BrowserAutomationAction::Drag { from, to } => {
            manager.assert_automation_generation(&request.browser_id, request.generation)?;
            let end =
                |end: &crate::browser::model::BrowserDragEnd| -> Result<page::DragEnd, IpcError> {
                    Ok(match end {
                        crate::browser::model::BrowserDragEnd::Element { reference } => {
                            page::DragEnd::Element {
                                expect: manager.observed_ref(
                                    &request.browser_id,
                                    request.generation,
                                    reference,
                                )?,
                                reference: reference.clone(),
                            }
                        }
                        crate::browser::model::BrowserDragEnd::Point { x, y } => {
                            page::DragEnd::Point {
                                x: x.as_f64().unwrap_or(f64::NAN),
                                y: y.as_f64().unwrap_or(f64::NAN),
                            }
                        }
                    })
                };
            Some((end(from)?, end(to)?))
        }
        _ => None,
    };
    // A postcondition the page already shows says nothing about this act: it is sampled
    // first, and such an act reports no `applied` at all instead of a false success.
    let already = match &postcondition {
        Some((script, _)) => {
            let raw = page::eval_agent(&app, manager, &request.browser_id, script.clone()).await?;
            observe::parse_check(&raw)?
        }
        None => false,
    };
    match (expect, drag) {
        (Some(expect), _) => {
            page::act_element(&app, manager, &request.browser_id, &request.action, &expect).await?
        }
        (None, Some((from, to))) => page::drag(&request.browser_id, &from, &to).await?,
        (None, None) => dispatch_untargeted_act(&app, manager, &request).await?,
    }
    let applied = match postcondition {
        Some(_) if already => None,
        Some((script, timeout_ms)) => Some(
            await_postcondition(
                &app,
                manager,
                &request.browser_id,
                script,
                timeout_ms.map(std::time::Duration::from_millis),
            )
            .await?,
        ),
        None => None,
    };
    Ok(crate::browser::model::BrowserActOutcome {
        dispatched: true,
        applied,
    })
}

/// Actions that address no element: a keypress, a window scroll, typing into whatever has
/// focus. They are fenced by the document generation only.
async fn dispatch_untargeted_act<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: &BrowserAutomationRequest,
) -> Result<(), IpcError> {
    manager.assert_automation_generation(&request.browser_id, request.generation)?;
    // A Chromium engine tab has trusted key input on every platform.
    let engine_tab = crate::browser::agent::page::is_engine_tab(&request.browser_id);
    if engine_tab {
        if !crate::browser::agent::page::trusted_act(&request.browser_id, &request.action).await? {
            let script = automation_script(&request.action)?;
            crate::browser::agent::service::recheck_act(&request.browser_id)?;
            let result =
                crate::browser::agent::page::eval(app, manager, &request.browser_id, script)
                    .await?;
            parse_type_refusal(request, &result)?;
        }
        return Ok(());
    }
    // A system webview tab takes the platform's trusted input (`trusted_input`) where its act
    // uses it: AppKit events on macOS, WebView2's DevTools `Input.*` on Windows, GDK events
    // on Linux.
    if dispatch_untargeted_trusted(app, manager, request).await? {
        return Ok(());
    }
    let state = manager.get_state(&request.browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    let script = automation_script(&request.action)?;
    crate::browser::agent::service::recheck_act(&request.browser_id)?;
    let result = eval_webview(webview, script).await?;
    parse_type_refusal(request, &result)?;
    Ok(())
}

/// The trusted form of an untargeted act on a system webview tab. `Ok(false)` leaves it to the
/// page script: a scroll, an action this platform's act keeps page-side, or (macOS) a key with no
/// key code on the US layout, which keeps the page-side keypress it always had.
async fn dispatch_untargeted_trusted<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    request: &BrowserAutomationRequest,
) -> Result<bool, IpcError> {
    use crate::browser::agent::trusted_input::{act_uses_trusted, Step, StepKind};
    use crate::browser::agent::{observe, page, service};
    match &request.action {
        BrowserAutomationAction::Keypress { key } if act_uses_trusted(StepKind::Key) => {
            let step = Step::Key(parse_keypress(key)?);
            match page::dispatch_trusted(app, manager, &request.browser_id, step).await {
                Ok(()) => Ok(true),
                Err(BrowserError::PlatformUnsupported(_)) if cfg!(target_os = "macos") => Ok(false),
                Err(error) => Err(error.into()),
            }
        }
        BrowserAutomationAction::Type {
            reference: None,
            text,
        } if act_uses_trusted(StepKind::InsertText) => {
            // Typing at the current focus never writes into a password field.
            service::recheck_act(&request.browser_id)?;
            let check = observe::focused_credential_check_script().to_string();
            observe::parse_act(&page::eval(app, manager, &request.browser_id, check).await?)?;
            page::dispatch_trusted(
                app,
                manager,
                &request.browser_id,
                Step::InsertText(text.clone()),
            )
            .await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// A type into an untargeted field reports a refused password field in-band. Reading the
/// result is what keeps a blocked credential from being reported as a successful keystroke,
/// on both the system-webview and the engine path.
pub(crate) fn parse_type_refusal(
    request: &BrowserAutomationRequest,
    result: &str,
) -> Result<(), BrowserError> {
    if matches!(request.action, BrowserAutomationAction::Type { .. }) {
        crate::browser::agent::observe::parse_act(result)?;
    }
    Ok(())
}

/// Whether the page reaches an act's postcondition before the timeout: `false` on timeout,
/// never an error for a page that simply did not change. Navigations are expected here (a
/// submit loads the next page), so a failed evaluation is retried until the deadline, as
/// `wait` does; only a closed tab ends it early. A page condition has no event to subscribe
/// to, so it is re-checked on a short interval.
async fn await_postcondition<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    script: String,
    timeout: Option<std::time::Duration>,
) -> Result<bool, IpcError> {
    let deadline = wait_deadline(tokio::time::Instant::now(), timeout);
    let interval = std::time::Duration::from_millis(250);
    loop {
        match crate::browser::agent::page::eval_agent(app, manager, browser_id, script.clone())
            .await
        {
            Ok(raw) => match crate::browser::agent::observe::parse_check(&raw) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                // An invalid selector never matches; say so instead of waiting it out.
                Err(error) => return Err(error.into()),
            },
            Err(BrowserError::NotFound(id)) => return Err(BrowserError::NotFound(id).into()),
            Err(_) => {}
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        tokio::time::sleep(interval.min(remaining)).await;
    }
}

/// Navigates the popup tab an opener created for one of its handles.
///
/// `window.open('')` followed by `handle.location.href = url` is the common OAuth shape:
/// the first assignment creates the tab, and every later one lands here.
///
/// The URL is page-originated, so it is validated under the Remote context (http(s) and
/// about:blank only): a page must not load local file:// HTML into its popup.
async fn navigate_linked_popup<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    opener_browser_id: &str,
    handle: &str,
    url: &str,
) -> Result<(), IpcError> {
    crate::browser::security::validate_url_remote(url)?;
    let Some(popup_browser_id) = crate::browser::popup::popup_for_handle(opener_browser_id, handle)
    else {
        tracing::warn!(
            opener = %opener_browser_id,
            handle = %handle,
            "popup navigation ignored: no open popup is linked to this handle"
        );
        return Ok(());
    };
    navigate_browser_session_with_context(
        app,
        manager,
        &popup_browser_id,
        url,
        crate::browser::security::BrowserSecurityContext::Remote,
    )
    .await
}

/// Closes the popup tab linked to `handle` for `opener_browser_id`.
///
/// If the popup tab is already created and registered, it emits `BROWSER_CLOSE_REQUESTED_EVENT`
/// for the popup tab (never the opener) and closes the popup session.
/// If the popup tab has not completed creation yet, it records a pending close so that
/// creation immediately discards the popup when ready, and marks the opener's handle closed
/// immediately without dropping or losing the request.
async fn close_linked_popup<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    opener_browser_id: &str,
    handle: &str,
) {
    if let Some(popup_browser_id) =
        crate::browser::popup::popup_for_handle(opener_browser_id, handle)
    {
        if let Err(error) = app.emit(
            crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
            crate::browser::model::BrowserCloseRequestedPayload {
                browser_id: popup_browser_id.clone(),
                reason: crate::browser::model::BrowserCloseReason::Closed,
                session_sequence: manager.session_sequence(&popup_browser_id),
            },
        ) {
            tracing::warn!(
                %error,
                popup = %popup_browser_id,
                opener = %opener_browser_id,
                handle = %handle,
                "failed to emit browser close requested event for linked popup"
            );
        }
        if let Err(error) = close_browser_session(app, manager, &popup_browser_id, None).await {
            // close_browser_session unlinks only after it finds the session; a popup whose
            // session is already gone would otherwise keep a stale handle -> popup link.
            crate::browser::popup::unlink(&popup_browser_id);
            tracing::warn!(
                %error,
                popup = %popup_browser_id,
                opener = %opener_browser_id,
                handle = %handle,
                "failed to close linked popup browser session"
            );
        }
    } else {
        crate::browser::popup::record_pending_close(opener_browser_id, handle);
        let script = crate::browser::popup::popup_closed_script(handle);
        if let Err(error) = eval_browser_session(app, manager, opener_browser_id, &script).await {
            tracing::warn!(
                %error,
                opener = %opener_browser_id,
                handle = %handle,
                "failed to evaluate popup_closed_script on opener for pending close"
            );
        }
    }
}

/// Shown in a refusal warning when the recipient tab has no recorded http origin.
const UNKNOWN_ORIGIN: &str = "(unknown origin)";

/// Delivers an opener's `popupHandle.postMessage(...)` into the child popup tab.
async fn deliver_popup_handle_message<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    opener_browser_id: &str,
    handle: &str,
    raw_message: &str,
) {
    let Some(popup_browser_id) = crate::browser::popup::popup_for_handle(opener_browser_id, handle)
    else {
        warn_popup_page(
            app,
            manager,
            opener_browser_id,
            "this popup handle is not linked to an open popup, so its message was not delivered",
        )
        .await;
        return;
    };
    let Some(message) = crate::browser::popup::parse_opener_message(raw_message) else {
        warn_popup_page(
            app,
            manager,
            opener_browser_id,
            "the popup handle postMessage payload was not valid JSON, so it was not delivered",
        )
        .await;
        return;
    };
    let Some(opener_origin) = manager
        .get_state(opener_browser_id)
        .ok()
        .and_then(|state| crate::browser::popup::origin_of(&state.url))
    else {
        warn_popup_page(
            app,
            manager,
            opener_browser_id,
            "this opener has no http origin, so its message was not delivered",
        )
        .await;
        return;
    };
    let popup_origin = manager
        .get_state(&popup_browser_id)
        .ok()
        .and_then(|state| crate::browser::popup::origin_of(&state.url));
    let (script, target_dest) = match message.target_origin.as_deref() {
        Some(target_origin)
            if !crate::browser::popup::target_origin_permits(
                popup_origin.as_deref(),
                Some(target_origin),
            ) =>
        {
            (
                crate::browser::popup::popup_message_rejected_script(
                    target_origin,
                    popup_origin.as_deref().unwrap_or(UNKNOWN_ORIGIN),
                    &opener_origin,
                ),
                opener_browser_id,
            )
        }
        _ => (
            crate::browser::popup::popup_message_script(&opener_origin, &message.data),
            popup_browser_id.as_str(),
        ),
    };
    if let Err(error) = eval_browser_session(app, manager, target_dest, &script).await {
        tracing::warn!(
            %error,
            popup = %popup_browser_id,
            "delivering an opener message to the popup failed"
        );
    }
}

/// Delivers a popup's `window.opener.postMessage(...)` into the opener tab.
///
/// The origin the opener sees is the popup's recorded URL origin, never the message's own
/// claim, and a `targetOrigin` that does not match the opener is refused with a console
/// warning in the opener rather than dropped in silence.
async fn deliver_popup_opener_message<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    popup_browser_id: &str,
    raw_message: &str,
) {
    let Some(link) = crate::browser::popup::lookup(popup_browser_id) else {
        warn_popup_page(
            app,
            manager,
            popup_browser_id,
            "this popup is not linked to an opener, so its message was not delivered",
        )
        .await;
        return;
    };
    let Some(message) = crate::browser::popup::parse_opener_message(raw_message) else {
        warn_popup_page(
            app,
            manager,
            popup_browser_id,
            "the window.opener.postMessage payload was not valid JSON, so it was not delivered",
        )
        .await;
        return;
    };
    let Some(popup_origin) = manager
        .get_state(popup_browser_id)
        .ok()
        .and_then(|state| crate::browser::popup::origin_of(&state.url))
    else {
        warn_popup_page(
            app,
            manager,
            popup_browser_id,
            "this popup has no http origin, so its message was not delivered",
        )
        .await;
        return;
    };
    let opener_origin = manager
        .get_state(&link.opener_browser_id)
        .ok()
        .and_then(|state| crate::browser::popup::origin_of(&state.url));
    let script = match message.target_origin.as_deref() {
        Some(target_origin)
            if !crate::browser::popup::target_origin_permits(
                opener_origin.as_deref(),
                Some(target_origin),
            ) =>
        {
            crate::browser::popup::opener_message_rejected_script(
                target_origin,
                opener_origin.as_deref().unwrap_or(UNKNOWN_ORIGIN),
                &popup_origin,
            )
        }
        _ => {
            crate::browser::popup::opener_message_script(&link.handle, &popup_origin, &message.data)
        }
    };
    if let Err(error) = eval_browser_session(app, manager, &link.opener_browser_id, &script).await {
        tracing::warn!(
            %error,
            opener = %link.opener_browser_id,
            "delivering a popup message to the opener failed"
        );
    }
}

/// Reports a routing failure inside the page that produced it, so it is visible in that
/// page's console and to `ferryx browser console` instead of vanishing.
async fn warn_popup_page<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    popup_browser_id: &str,
    reason: &str,
) {
    tracing::warn!(popup = %popup_browser_id, reason = %reason, "popup message not delivered");
    let script = crate::browser::popup::page_warning_script(reason);
    if let Err(error) = eval_browser_session(app, manager, popup_browser_id, &script).await {
        tracing::debug!(
            %error,
            popup = %popup_browser_id,
            "could not report the routing failure in the popup page"
        );
    }
}

/// A close named an older session of an id that was created again since; the live one stays.
pub const BROWSER_SESSION_SUPERSEDED: &str = "BROWSER_SESSION_SUPERSEDED";

/// Ends `browser_id`'s session. With `session_sequence`, a session registered after that one
/// (the same id created again while the close was on its way) is left running and the call
/// fails with [`BROWSER_SESSION_SUPERSEDED`].
pub async fn close_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    session_sequence: Option<u64>,
) -> Result<(), IpcError> {
    let session = manager
        .remove_session_unless_newer(browser_id, session_sequence)
        .map_err(|live| {
            IpcError::new(
                crate::ipc::error::IpcErrorCode::Custom(BROWSER_SESSION_SUPERSEDED.into()),
                format!("browser {browser_id} was opened again (session {live}); the close was for an older session"),
            )
        })?
        .ok_or_else(|| BrowserError::NotFound(browser_id.to_string()))?;
    crate::browser::agent::service::tab_closed(browser_id);
    forget_webview_dialogs(browser_id, &session.webview_label);
    crate::window_registry::release_owner(app, browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    crate::browser::agent::cef_backend::forget(browser_id);
    crate::browser::bridge::forget_webview(app, &session.webview_label);
    CREATED_SESSION_IDS.lock().retain(|id| id != browser_id);
    crate::browser::site_permissions::forget_browser(browser_id);
    crate::browser::media::forget_browser(browser_id);
    // The Now Playing card outlives the tab that produced it, so a closed tab has to publish
    // its empty state; the forgetting above already dropped the throttle that would suppress it.
    crate::browser::media::publish(
        app,
        crate::browser::media::BrowserMediaState::empty(browser_id),
    );
    crate::browser::sign_in_handoff::untrack(browser_id);
    crate::ipc::browser_library::forget_tab(browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::cef_engine::close(browser_id) {
        crate::browser::popup::forget_opener(browser_id);
        if !session.profile_id.is_private() {
            release_desktop_profile_lock_if_idle(session.profile_id.as_str());
        }
        return Ok(());
    }
    // As an opener, this tab's pending closes and popup links can never be consumed again.
    crate::browser::popup::forget_opener(browser_id);
    // The link is removed before any await so a failed notification cannot leave it behind.
    let popup_link = crate::browser::popup::unlink(browser_id);
    // Take the tab off screen before notifying the opener, which can wait up to the eval
    // timeout.
    #[cfg(target_os = "linux")]
    {
        let browser_id_clone = browser_id.to_string();
        let _ = app.run_on_main_thread(move || {
            let _ = crate::browser::linux::implementation::detach_child(&browser_id_clone);
        });
    }
    if let Some(webview) = app.get_webview(&session.webview_label) {
        let _ = webview.close();
    }
    // A closing popup is how the opener learns the popup is gone. Closing the tab -- by the
    // user, by the page, or by the host -- has to flip the handle's `closed`, or a library
    // polling popup.closed never sees the cancel.
    if let Some(link) = popup_link {
        let script = crate::browser::popup::popup_closed_script(&link.handle);
        if let Err(error) =
            eval_browser_session(app, manager, &link.opener_browser_id, &script).await
        {
            tracing::warn!(
                %error,
                opener = %link.opener_browser_id,
                "notifying the opener that its popup closed failed"
            );
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn cmd_browser_close<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    session_sequence: Option<u64>,
) -> Result<(), IpcError> {
    browser_close_outcome(
        &browser_id,
        close_browser_session(&app, manager.inner(), &browser_id, session_sequence).await,
    )
}

/// What a close from the UI reports: an id already gone is closed, and a close for an older
/// session of a re-created id is ignored, leaving the new session and its save prompt alone.
fn browser_close_outcome(browser_id: &str, closed: Result<(), IpcError>) -> Result<(), IpcError> {
    if let Err(IpcError {
        code: crate::ipc::error::IpcErrorCode::Custom(code),
        message,
        ..
    }) = &closed
    {
        if code == BROWSER_SESSION_SUPERSEDED {
            tracing::debug!(browser_id = %browser_id, %message, "ignored a close for an older browser session");
            return Ok(());
        }
    }
    crate::ipc::browser_vault::forget_browser(browser_id);
    match closed {
        Err(IpcError {
            code: crate::ipc::error::IpcErrorCode::BrowserNotFound,
            ..
        }) => Ok(()),
        other => other,
    }
}

#[tauri::command]
pub async fn cmd_browser_list(
    manager: State<'_, Arc<BrowserManager>>,
) -> Result<Vec<BrowserSessionSummary>, IpcError> {
    Ok(manager.list_sessions())
}

/// Every tab `ferryx browser list` reports: live sessions on the engine they run on, then the
/// suspended tabs, each on the engine its session would open on now, resolved exactly as the
/// create (restore, lease) resolves it. What the tab last ran on is not that engine: a site
/// pinned or unpinned since, or a changed profile, moves it. A tab whose create would be refused
/// ([`SystemEngineLacksProfile`]) is listed on the system engine its pin asks for.
pub(crate) async fn list_tabs<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
) -> Vec<BrowserSessionSummary> {
    let mut tabs = manager.list_sessions_with_suspended();
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    for summary in tabs.iter_mut().filter(|summary| summary.suspended) {
        if let Some(tab) = manager.suspended_tab(&summary.browser_id) {
            let request = tab.create_request();
            summary.engine = create_engine(app, &request, creation_is_popup(&request, None))
                .await
                .unwrap_or(crate::browser::BrowserEngine::System);
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let _ = app;
    tabs
}

/// The UI reports the tabs it holds without a session (restored off screen, unloaded), so
/// `ferryx browser list` shows them and a controller's lease can bring one back. Each report
/// replaces the last.
#[tauri::command]
pub async fn cmd_browser_set_suspended(
    manager: State<'_, Arc<BrowserManager>>,
    tabs: Vec<crate::browser::SuspendedBrowser>,
) -> Result<(), IpcError> {
    manager.set_suspended(tabs);
    Ok(())
}

/// Where the engine and its per-tab caches live: the app data dir, or `FERRYX_DATA_DIR` when an
/// isolated (QA or test) instance set it, so such a run never touches the real install.
pub(crate) fn engine_data_dir<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<std::path::PathBuf, IpcError> {
    crate::browser::data_paths::app_data_root(app)
        .map_err(|error| IpcError::new(crate::ipc::error::IpcErrorCode::IoError, error))
}

/// The engine a new tab asks for. Chromium is the default for every new tab, in a workspace pane
/// and in Browser mode alike. Only a popup (its page's `window.opener` link) and a site the user
/// pinned to the system engine (codecs Chromium lacks) ask for the system webview; a window that
/// cannot host the engine (see `wayland_engine_notice`) is the one other exception, decided once
/// the engine is found.
///
/// `chosen` is the user's engine choice for the tab or its site (the codec bar, the pane's engine
/// menu, Settings). A pin to the system engine always wins, in the tab's own profile:
/// `system_keeps_profile` says whether the system engine has a store for that profile. Windows and
/// Linux give every profile its own system-webview folder; macOS WebKit has only the default
/// store, so a named profile there cannot open a pinned site at all. That is refused
/// ([`SystemEngineLacksProfile`]) rather than opened on Chromium against the pin or in another
/// profile's cookie jar.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn requested_engine(
    is_popup: bool,
    chosen: Option<crate::browser::BrowserEngine>,
    system_keeps_profile: bool,
) -> Result<crate::browser::BrowserEngine, SystemEngineLacksProfile> {
    use crate::browser::BrowserEngine::{Chromium, System};
    match (is_popup, chosen) {
        (true, _) => Ok(System),
        (false, Some(System)) if system_keeps_profile => Ok(System),
        (false, Some(System)) => Err(SystemEngineLacksProfile),
        (false, _) => Ok(Chromium),
    }
}

/// A site pinned to the system engine, in a profile the system engine keeps no store for.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SystemEngineLacksProfile;

/// Whether the system engine keeps a store for `profile` on this platform.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn system_engine_keeps_profile(profile: Option<&BrowserProfileId>) -> bool {
    !(cfg!(target_os = "macos") && profile.is_some_and(BrowserProfileId::is_named))
}

/// The engine a create of `request` asks for ([`requested_engine`]), with the user's choice for
/// the tab or its site read now. Every create resolves its engine here, and so does the list
/// for a suspended tab ([`list_tabs`]). A refusal is `BROWSER_PROFILE_ENGINE_UNAVAILABLE`, with
/// the profile, site and engine in its details.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn create_engine<R: tauri::Runtime>(
    app: &AppHandle<R>,
    request: &CreateBrowserRequest,
    is_popup: bool,
) -> Result<crate::browser::BrowserEngine, IpcError> {
    let chosen = crate::browser::codec_fallback::chosen_engine(
        app,
        request.browser_id.as_deref(),
        &request.url,
    )
    .await;
    requested_engine(
        is_popup,
        chosen,
        system_engine_keeps_profile(request.profile.as_ref()),
    )
    .map_err(|SystemEngineLacksProfile| {
        let profile = request
            .profile
            .as_ref()
            .map(BrowserProfileId::as_str)
            .unwrap_or("default");
        let site = url::Url::parse(&request.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| request.url.clone());
        IpcError::new(
            IpcErrorCode::BrowserProfileEngineUnavailable,
            format!(
                "{site} is set to open in the system engine, which has no store for the browser profile \"{profile}\" here; open it in the default profile or let the site use Chromium"
            ),
        )
        .with_details(serde_json::json!({ "profile": profile, "site": site, "engine": "system" }))
    })
}

/// The engine a Chromium tab opens with. A release build carries the engine in its resources, so
/// the first tab that asks for it installs that copy instead of opening on the system webview.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
async fn default_engine_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Option<std::path::PathBuf> {
    let data_dir = engine_data_dir(app).ok()?;
    if let Some(dir) = crate::browser::cef_engine::engine_dir(&data_dir) {
        return Some(dir);
    }
    ensure_bundled_engine(app).await;
    crate::browser::cef_engine::engine_dir(&data_dir)
}

/// Installs the bundled engine at most once per run, the first time a tab or Settings needs it, so
/// new tabs open on Chromium with no user step. A user's Remove holds across runs (see
/// `engine_install::auto_install_bundled`) until Settings' Restore. A failure is logged and
/// leaves tabs on the system webview; Settings still offers the install.
async fn ensure_bundled_engine<R: tauri::Runtime>(app: &AppHandle<R>) {
    static ENSURED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    ENSURED
        .get_or_init(|| async {
            if let Err(error) =
                install_bundled_engine(app, crate::browser::engine_install::auto_install_bundled)
                    .await
            {
                tracing::warn!(
                    "could not install the bundled Chromium engine: {}",
                    error.message
                );
            }
        })
        .await;
}

/// Installs the engine staged in the app's resources with `install` (the run's own
/// `auto_install_bundled`, or the explicit `install_bundled`) when no engine is active; `None`
/// when nothing was installed.
async fn install_bundled_engine<R: tauri::Runtime>(
    app: &AppHandle<R>,
    install: crate::browser::engine_install::BundledInstall,
) -> Result<Option<std::path::PathBuf>, IpcError> {
    let data_dir = engine_data_dir(app)?;
    let resource_dir = app.path().resource_dir().map_err(|error| {
        IpcError::new(crate::ipc::error::IpcErrorCode::IoError, error.to_string())
    })?;
    let dir: Option<std::path::PathBuf> = crate::ipc::run_blocking(move || {
        install(&data_dir, &resource_dir, ENGINE_EXECUTABLE).map_err(engine_install_error)
    })
    .await?;
    #[cfg(target_os = "windows")]
    if let Some(dir) = &dir {
        let dir = dir.clone();
        crate::ipc::run_blocking(move || {
            crate::browser::cef_engine::grant_sandbox_read(&dir).map_err(IpcError::from)
        })
        .await?;
    }
    Ok(dir)
}

use crate::ipc::browser_engine::install_error as engine_install_error;

/// Whether the Chromium engine is installed (a release build installs its bundled copy first). New
/// tabs use it once it is.
#[tauri::command]
pub async fn cmd_browser_engine_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    ensure_bundled_engine(&app).await;
    let data_dir = engine_data_dir(&app)?;
    let inactive = engine_inactive_reason(&app);
    crate::ipc::run_blocking(move || {
        Ok(crate::browser::engine_install::mark_inactive(
            crate::browser::engine_install::status(&data_dir, ENGINE_EXECUTABLE),
            inactive,
        ))
    })
    .await
}

/// Downloads, verifies (signed manifest, size, SHA-256) and installs the Chromium engine for
/// this platform, keeping the engine it replaces for rollback. Failures carry the typed reason
/// in `details` (see `engine_install::InstallError`).
#[tauri::command]
pub async fn cmd_browser_engine_install<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    use crate::browser::engine_install;
    let data_dir = engine_data_dir(&app)?;
    let inactive = engine_inactive_reason(&app);
    let progress_app = app.clone();
    let mut on_progress = move |received: u64, total: u64| {
        let _ = progress_app.emit(
            BROWSER_ENGINE_INSTALL_PROGRESS_EVENT,
            EngineInstallProgress {
                received_bytes: received,
                total_bytes: Some(total),
            },
        );
    };
    let dir = engine_install::install_published(&data_dir, ENGINE_EXECUTABLE, &mut on_progress)
        .await
        .map_err(engine_install_error)?;
    crate::ipc::run_blocking(move || {
        #[cfg(target_os = "windows")]
        crate::browser::cef_engine::grant_sandbox_read(&dir).map_err(IpcError::from)?;
        #[cfg(not(target_os = "windows"))]
        let _ = dir;
        Ok(engine_install::mark_inactive(
            engine_install::status(&data_dir, ENGINE_EXECUTABLE),
            inactive,
        ))
    })
    .await
}

/// Emitted with an [`EngineInstallProgress`] while the engine archive downloads.
pub const BROWSER_ENGINE_INSTALL_PROGRESS_EVENT: &str = "browser_engine_install_progress";

/// Installs the Chromium engine staged inside the app's resources (a release bundle), without a
/// network call: the payload is re-verified against the signed manifest's size and SHA-256 and
/// unpacked with the same active-pointer write as the on-demand install. A bundle without the
/// payload, or one whose payload fails verification, reports `NotInstalled` (the UI then offers
/// the on-demand install, which stays the upgrade channel).
#[tauri::command]
pub async fn cmd_browser_engine_install_bundled<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    use crate::browser::engine_install;
    let inactive = engine_inactive_reason(&app);
    install_bundled_engine(&app, engine_install::install_bundled).await?;
    let data_dir = engine_data_dir(&app)?;
    crate::ipc::run_blocking(move || {
        Ok(engine_install::mark_inactive(
            engine_install::status(&data_dir, ENGINE_EXECUTABLE),
            inactive,
        ))
    })
    .await
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineInstallProgress {
    pub received_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// Removes every installed engine; open Chromium tabs keep running until closed.
#[tauri::command]
pub async fn cmd_browser_engine_remove<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<crate::browser::engine_install::EngineStatus, IpcError> {
    use crate::browser::engine_install;
    let data_dir = engine_data_dir(&app)?;
    crate::ipc::run_blocking(move || {
        engine_install::remove_all(&data_dir).map_err(engine_install_error)?;
        Ok(engine_install::status(&data_dir, ENGINE_EXECUTABLE))
    })
    .await
}

/// The engine's executable name, also on platforms without a Chromium backend yet.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub(crate) const ENGINE_EXECUTABLE: &str = crate::browser::cef_engine::ENGINE_EXE;
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
pub(crate) const ENGINE_EXECUTABLE: &str = "ferryx_engine";

/// Why an installed engine cannot run in this session, if it cannot.
pub(crate) fn engine_inactive_reason<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Option<crate::browser::engine_install::Inactive> {
    #[cfg(target_os = "linux")]
    if let Err(reason) = linux_engine_parent(app) {
        return Some(crate::browser::engine_install::Inactive {
            reason: crate::browser::cef_engine::WAYLAND_REASON,
            detail: reason.map(crate::browser::cef_engine::OffscreenUnavailable::token),
        });
    }
    let _ = app;
    None
}

/// What the primary app window's engine is started with: its X window, or off-screen painting
/// on a native Wayland window that supports it. X11 or Wayland is a property of the whole
/// session, so every app window answers the same. The error's cause is `None` without a window.
#[cfg(target_os = "linux")]
fn linux_engine_parent<R: tauri::Runtime>(
    app: &AppHandle<R>,
) -> Result<isize, Option<crate::browser::cef_engine::OffscreenUnavailable>> {
    let window = crate::window_registry::primary_window(app).ok_or(None)?;
    crate::browser::cef_engine::engine_parent(&window).map_err(Some)
}

/// Whether this session's Chromium tabs paint off screen (a native Wayland window): the pane
/// then draws Ferryx's own toolbar and forwards input to the page.
#[tauri::command]
pub fn cmd_browser_engine_offscreen<R: tauri::Runtime>(app: AppHandle<R>) -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_engine_parent(&app) == Ok(crate::browser::cef_engine::OFFSCREEN_PARENT)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = app;
        false
    }
}

/// The pane notice for a tab that would have used the installed engine but cannot, because the
/// session has neither an X window nor off-screen support to put it in. Nothing to say when
/// the engine is not installed.
#[cfg(target_os = "linux")]
fn wayland_engine_notice(engine_installed: bool, has_engine_parent: bool) -> Option<&'static str> {
    (engine_installed && !has_engine_parent)
        .then_some(crate::browser::cef_engine::WAYLAND_FALLBACK_MESSAGE)
}

/// Where a pane's engine window goes, in the units the platform module places it in: pixels
/// inside the main window on Windows and Linux, screen points (top-left origin) on macOS,
/// where the engine window is a separate window over the main one.
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
fn cef_pane_rect<R: tauri::Runtime>(
    main_window: &tauri::Window<R>,
    bounds: &LogicalRect,
) -> crate::browser::cef_engine::PhysicalRect {
    let scale = main_window.scale_factor().unwrap_or(1.0);
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        crate::browser::cef_engine::to_physical(bounds, scale)
    }
    #[cfg(target_os = "macos")]
    {
        let origin = main_window
            .inner_position()
            .map(|position| position.to_logical::<f64>(scale))
            .unwrap_or_default();
        crate::browser::cef_engine::to_physical(
            &LogicalRect {
                x: origin.x + bounds.x,
                y: origin.y + bounds.y,
                width: bounds.width,
                height: bounds.height,
            },
            1.0,
        )
    }
}

/// Moves the engine windows of `window`'s tabs back over their panes after that app window
/// moved, resized or came to the front. Only macOS needs it: there the engine windows are
/// separate windows, while on Windows they are children that move with their window.
#[cfg(target_os = "macos")]
pub(crate) fn follow_app_window<R: tauri::Runtime>(
    window: &tauri::Window<R>,
    manager: &BrowserManager,
) {
    for browser_id in crate::browser::cef_engine::tab_ids() {
        let owned = crate::window_registry::window_for_session(window.app_handle(), &browser_id)
            .is_some_and(|owner| owner.label() == window.label());
        if !owned {
            continue;
        }
        if let Ok(Some(bounds)) = manager.get_bounds(&browser_id) {
            crate::browser::cef_engine::set_bounds(&browser_id, cef_pane_rect(window, &bounds));
        }
    }
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, PartialEq, Eq)]
enum WindowsOpenRequest<'a> {
    ShellExecute { target: &'a str },
}

#[cfg(any(target_os = "windows", test))]
fn windows_open_request(target: &str) -> WindowsOpenRequest<'_> {
    WindowsOpenRequest::ShellExecute { target }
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

#[cfg(any(target_os = "windows", test))]
fn shell_execute_result(result: isize) -> std::io::Result<()> {
    if result <= 32 {
        return Err(std::io::Error::other(format!(
            "ShellExecuteW failed with code {result}"
        )));
    }
    Ok(())
}

pub(crate) fn open_system_target(target: &std::ffi::OsStr) -> Result<(), IpcError> {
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
fn open_with_first_available(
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

#[tauri::command]
pub async fn cmd_browser_open_external(url: String) -> Result<(), IpcError> {
    let valid_url = crate::browser::validate_url(&url)?;
    crate::ipc::run_blocking::<(), _>(move || {
        #[cfg(target_os = "windows")]
        let WindowsOpenRequest::ShellExecute { target } = windows_open_request(&valid_url);
        #[cfg(not(target_os = "windows"))]
        let target = valid_url.as_str();
        open_system_target(std::ffi::OsStr::new(target))
    })
    .await
}

/// Carries out the guest's native new-window request (the webview always gets Deny). Windows
/// sends a window.open click both here and through the broker; whichever arrives second finds
/// the other's popup claim and does nothing, so one click opens one tab and raises no offer.
/// Only a request that opens a tab records a claim; any other request just takes the broker's.
fn handle_native_new_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    url: &tauri::Url,
) {
    use crate::browser::bridge::{new_window_policy, NewWindowDecision};
    use crate::browser::model::BrowserSchemeKind;
    let now = std::time::Instant::now();
    let state = manager.get_state(browser_id).ok();
    let kind = state
        .as_ref()
        .map(|state| state.trusted_bridge)
        .unwrap_or_default();
    let attested = new_window_attested(manager, browser_id, url.as_str());
    let http = matches!(url.scheme(), "http" | "https");
    let decision = new_window_policy(kind, url.as_str(), attested);
    if decision == NewWindowDecision::OfferTab {
        let Some(state) = state else { return };
        // The tab's id is chosen here so a broker popupOpen for the same click that arrives
        // later can bind its handle to this tab (see trusted_bridge_sink).
        let new_browser_id = uuid::Uuid::new_v4().to_string();
        // One locked check-and-record: false means the broker already opened this click.
        if !manager.claim_native_popup(browser_id, url.as_str(), &new_browser_id, now) {
            return;
        }
        if !manager.admit_popup_open(browser_id, now) {
            // No tab opens, so a broker popupOpen for this click must open its own.
            manager.release_native_popup_claim(browser_id, &new_browser_id);
            return;
        }
        // Only the page's own window.open (the shim's scripted-open note) gets a window.opener.
        // A context-menu "open in new window", shift-click or iframe `_blank` tab gets none, as
        // in a real browser, and stays eligible for the engine.
        let scripted = manager.take_scripted_open(browser_id, url.as_str(), now);
        if scripted {
            // Linked before the tab exists, so creation builds it as this tab's popup even when
            // the broker popupOpen comes late; that popupOpen replaces this host-made handle
            // with the page's own.
            crate::browser::popup::link(
                &new_browser_id,
                browser_id,
                &native_popup_handle(&new_browser_id),
            );
        }
        emit_to_opener_window(
            app,
            browser_id,
            crate::browser::guest::BROWSER_OPEN_REQUESTED_EVENT,
            BrowserOpenRequestedPayload {
                browser_id: browser_id.to_string(),
                target_url: url.to_string(),
                profile_id: state.profile_id,
                worktree_path: state.worktree_path,
                opener_browser_id: scripted.then(|| browser_id.to_string()),
                popup_handle: None,
                new_browser_id: Some(new_browser_id),
            },
        );
        return;
    }
    // The broker already opened this click as a tab. Broker popups are http(s) only.
    if http && manager.take_broker_popup_claim(browser_id, url.as_str(), now) {
        return;
    }
    if let NewWindowDecision::DenyWithWarning(reason) = decision {
        tracing::warn!(browser_id = %browser_id, url = %url, reason, "native new window denied");
        let app = app.clone();
        let manager = Arc::clone(manager);
        let browser_id = browser_id.to_string();
        let script =
            crate::browser::popup::page_warning_script(&format!("[ferryx] {reason}: {url}"));
        tauri::async_runtime::spawn(ferryx_foundation::task::boxed(async move {
            if let Err(error) = eval_browser_session(&app, &manager, &browser_id, &script).await {
                tracing::debug!(%error, "could not report a denied new window to the page");
            }
        }));
    }
    // Unproven: the user decides from the offer bar instead of the page.
    if http {
        if native_web_offer_allowed(kind, cfg!(target_os = "windows")) {
            offer_new_window(
                app,
                manager,
                browser_id,
                url.as_str(),
                BrowserSchemeKind::Web,
            );
        }
    } else if crate::browser::bridge::validate_external_scheme_url(url.as_str()).is_ok() {
        offer_new_window(
            app,
            manager,
            browser_id,
            url.as_str(),
            BrowserSchemeKind::External,
        );
    }
}

/// Sends a tab's open request to the one window that owns the opener tab (else the primary
/// window), so exactly one window creates the new tab or declines it. With no window at all
/// (headless tests) it broadcasts.
fn emit_to_opener_window<R: tauri::Runtime, S: serde::Serialize + Clone>(
    app: &AppHandle<R>,
    opener_browser_id: &str,
    event: &str,
    payload: S,
) {
    let sent = match opener_window_label(app, opener_browser_id) {
        Some(label) => app.emit_to(label.as_str(), event, payload),
        None => app.emit(event, payload),
    };
    if let Err(error) = sent {
        tracing::warn!(%error, opener = %opener_browser_id, event, "could not send a browser open request");
    }
}

/// Emits `browser_page_focused` to the app window owning `browser_id` when native focus
/// enters that page due to user interaction (change-only, programmatic-focus suppressed).
pub(crate) fn note_user_page_focused<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    window_label: Option<&str>,
    browser_id: &str,
) {
    if manager.get_state(browser_id).is_err() {
        return;
    }
    let resolved_label = window_label
        .filter(|label| crate::window_registry::is_app_window_label(label))
        .map(str::to_string)
        .or_else(|| opener_window_label(app, browser_id));
    if !manager.record_user_page_focus(resolved_label.as_deref(), browser_id) {
        return;
    }
    let payload = BrowserPageFocusedPayload {
        browser_id: browser_id.to_string(),
    };
    let sent = match resolved_label.as_deref() {
        Some(label) => app.emit_to(label, BROWSER_PAGE_FOCUSED_EVENT, payload),
        None => app.emit(BROWSER_PAGE_FOCUSED_EVENT, payload),
    };
    if let Err(error) = sent {
        tracing::warn!(%error, browser_id = %browser_id, "could not emit browser_page_focused");
    }
}

/// The window an opener tab's open requests go to: the window hosting its system webview,
/// else its recorded owner (an engine tab), else the primary window.
fn opener_window_label<R: tauri::Runtime>(
    app: &AppHandle<R>,
    opener_browser_id: &str,
) -> Option<String> {
    let webview_window = app
        .try_state::<Arc<BrowserManager>>()
        .and_then(|manager| manager.get_state(opener_browser_id).ok())
        .and_then(|state| app.get_webview(&state.webview_label))
        .map(|webview| webview.window().label().to_string())
        .filter(|label| crate::window_registry::is_app_window_label(label));
    webview_window.or_else(|| {
        crate::window_registry::window_for_session(app, opener_browser_id)
            .map(|window| window.label().to_string())
    })
}

/// Whether an unproven native web new-window request raises the offer bar. Only on Windows
/// does an Isolated tab's broker also see these clicks (the shim runs the native window.open
/// alongside its popupOpen), so the broker opens them there. Elsewhere the broker runs in the
/// top frame only, and iframe `_blank` links and "open in new window" arrive only here.
fn native_web_offer_allowed(
    kind: crate::browser::bridge::TrustedBridgeKind,
    windows: bool,
) -> bool {
    kind != crate::browser::bridge::TrustedBridgeKind::Isolated || !windows
}

/// The opener-side handle of a popup tab opened from a native new-window request, before (or
/// without) the page's own popupOpen handle. No page handle object has this id, so the
/// opener's handle lookups miss it harmlessly.
fn native_popup_handle(popup_browser_id: &str) -> String {
    format!("native-{popup_browser_id}")
}

/// A native new-window request for `url` is proven when the platform saw the user ask for
/// exactly that URL within the activation window (only Windows records these today).
fn new_window_attested(manager: &BrowserManager, browser_id: &str, url: &str) -> bool {
    let window = std::time::Duration::from_millis(crate::browser::bridge::ACTIVATION_WINDOW_MS);
    let now = std::time::Instant::now();
    let Ok(normalized) = tauri::Url::parse(url).map(|parsed| parsed.to_string()) else {
        return false;
    };
    manager
        .recent_native_user_initiated(browser_id)
        .iter()
        .any(|(seen, at)| {
            *seen == normalized
                && now
                    .checked_duration_since(*at)
                    .is_some_and(|age| age <= window)
        })
}

fn is_external_scheme_target(url: &str) -> bool {
    crate::browser::bridge::validate_external_scheme_url(url).is_ok()
}

/// Records `url` as the tab's pending offer and asks the UI to show the offer bar. While the
/// tab's prompt is up a later offer is dropped, matching the UI's one-prompt-per-tab rule.
fn offer_new_window<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    url: &str,
    scheme_kind: crate::browser::model::BrowserSchemeKind,
) {
    if !manager.offer_new_window(browser_id, url) {
        return;
    }
    let _ = app.emit(
        crate::browser::model::BROWSER_NEW_WINDOW_OFFER_EVENT,
        crate::browser::model::BrowserNewWindowOffer {
            browser_id: browser_id.to_string(),
            url: url.to_string(),
            scheme_kind,
        },
    );
}

/// The pane answered a certificate or sign-in challenge. The id names its tab, so an answer
/// from another tab is refused before the waiting challenge is taken.
#[tauri::command]
pub async fn cmd_browser_answer_challenge(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    challenge_id: String,
    answer: crate::browser::model::BrowserChallengeAnswer,
) -> Result<(), IpcError> {
    if !crate::browser::load_error::challenge_belongs_to(&challenge_id, &browser_id) {
        return Err(BrowserError::NotFound(challenge_id).into());
    }
    let sender = manager
        .take_challenge(&challenge_id)
        .ok_or_else(|| BrowserError::NotFound(challenge_id.clone()))?;
    // The engine side may have timed out between take and send; the answer is then moot.
    let _ = sender.send(answer);
    Ok(())
}

/// The user confirmed an external-scheme offer: hands the link to the OS handler.
#[tauri::command]
pub async fn cmd_browser_open_external_scheme(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<(), IpcError> {
    // Taken before validation so a link that fails it still frees the tab's offer slot.
    let offered = manager.take_new_window_offer(&browser_id, &url);
    let valid_url = crate::browser::bridge::validate_external_scheme_url(&url)
        .map_err(|error| IpcError::new(IpcErrorCode::BrowserUrlInvalid, error.to_string()))?;
    if !offered && !manager.take_new_window_offer(&browser_id, &valid_url) {
        return Err(IpcError::new(
            IpcErrorCode::BrowserUrlInvalid,
            "this tab did not offer that link",
        ));
    }
    crate::ipc::run_blocking::<(), _>(move || {
        #[cfg(target_os = "windows")]
        let WindowsOpenRequest::ShellExecute { target } = windows_open_request(&valid_url);
        #[cfg(not(target_os = "windows"))]
        let target = valid_url.as_str();
        open_system_target(std::ffi::OsStr::new(target))
    })
    .await
}

/// The user dismissed (or let expire) the offer prompt for `url`: the tab may offer again.
#[tauri::command]
pub async fn cmd_browser_dismiss_new_window_offer(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    url: String,
) -> Result<(), IpcError> {
    manager.take_new_window_offer(&browser_id, &url);
    Ok(())
}

/// The UI will not create native new-window tab `new_browser_id` for opener `browser_id` (a
/// remote host owns the window): drop its popup link and claim so neither points at a tab that
/// never exists, and a broker popupOpen for the click is not bound to it.
#[tauri::command]
pub async fn cmd_browser_decline_native_popup(
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    new_browser_id: String,
) -> Result<(), IpcError> {
    decline_native_popup(&manager, &browser_id, &new_browser_id);
    Ok(())
}

fn decline_native_popup(manager: &BrowserManager, opener_browser_id: &str, new_browser_id: &str) {
    manager.release_native_popup_claim(opener_browser_id, new_browser_id);
    // Only a link to this opener and only while no session exists: never a live tab's link.
    if manager.get_state(new_browser_id).is_err()
        && crate::browser::popup::lookup(new_browser_id)
            .is_some_and(|link| link.opener_browser_id == opener_browser_id)
    {
        crate::browser::popup::unlink(new_browser_id);
    }
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn cmd_open_file_path<R: tauri::Runtime>(
    app: AppHandle<R>,
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::DaemonClient>>,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    workspace_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    editor: Option<String>,
) -> Result<bool, IpcError> {
    open_file_path_admitted(
        Some(daemon_client.inner()),
        path,
        cwd,
        session_id,
        workspace_id,
        line,
        col,
        editor,
        crate::ipc::file_preview_contract::app_remote_files_root(&app),
    )
    .await
}

/// Testable core of `cmd_open_file_path`, independent of Tauri state.
///
/// Resolution order for the terminal working directory:
/// 1. `sessionId` — the live cwd of that local backend session, via the
///    existing daemon cwd cache/describe machinery. Remote sessions are
///    refused here rather than resolved against an unrelated local path.
/// 2. `cwd` — the caller-supplied directory.
/// 3. neither — the path must be absolute or `~`-rooted to resolve.
///
/// Session lookup failures pass through
/// [`crate::ipc::file_preview_contract::admit_session_cwd`]; without a
/// remote-files cache root no remote session may open an absolute path.
pub async fn open_file_path_request(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    editor: Option<String>,
) -> Result<bool, IpcError> {
    open_file_path_admitted(
        daemon_client,
        path,
        cwd,
        session_id,
        None,
        line,
        col,
        editor,
        None,
    )
    .await
}

/// [`open_file_path_request`] with the remote-files cache root that remote
/// sessions may open fetched files from, and the caller's workspace id that
/// decides whether a failed session lookup may fall back to the local disk.
#[allow(clippy::too_many_arguments)]
pub async fn open_file_path_admitted(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    path: String,
    cwd: Option<String>,
    session_id: Option<String>,
    workspace_id: Option<String>,
    line: Option<u32>,
    col: Option<u32>,
    editor: Option<String>,
    remote_files_root: Option<std::path::PathBuf>,
) -> Result<bool, IpcError> {
    let editor = crate::ipc::file_link::EditorTarget::parse(editor.as_deref())?;
    let cwd = admit_file_open(
        daemon_client,
        &path,
        cwd,
        session_id,
        workspace_id,
        editor,
        remote_files_root,
    )
    .await?;

    crate::ipc::run_blocking::<bool, _>(move || {
        crate::ipc::file_link::open_file_link_blocking(&path, cwd.as_deref(), line, col, editor)
    })
    .await
}

/// Admission half of [`open_file_path_admitted`]: resolves the cwd the open may
/// use and refuses OS-opener launches of fetched remote-files cache files that
/// are not passive documents. Never launches anything.
pub async fn admit_file_open(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    path: &str,
    cwd: Option<String>,
    session_id: Option<String>,
    workspace_id: Option<String>,
    editor: crate::ipc::file_link::EditorTarget,
    remote_files_root: Option<std::path::PathBuf>,
) -> Result<Option<String>, IpcError> {
    let session_id = session_id.filter(|id| !id.is_empty());
    let path = path.to_string();

    let admission = match session_id.as_deref() {
        Some(session_id) => {
            let session = resolve_session_cwd(daemon_client, session_id).await;
            let admit_path = path.clone();
            let fallback_cwd = cwd.clone().map(std::path::PathBuf::from);
            let root = remote_files_root.clone();
            crate::ipc::run_blocking(move || {
                crate::ipc::file_preview_contract::admit_session_cwd_admission(
                    &admit_path,
                    session,
                    workspace_id.as_deref(),
                    fallback_cwd,
                    root.as_deref(),
                )
            })
            .await?
        }
        None => crate::ipc::file_preview_contract::SessionCwdAdmission::Cwd(None),
    };
    let admitted_from_cache =
        admission == crate::ipc::file_preview_contract::SessionCwdAdmission::FetchedRemoteFile;
    let resolved_cwd = admission.cwd();
    let cwd =
        if session_id.is_some() {
            if resolved_cwd.is_none()
                && !crate::ipc::file_link::is_absolute_token(&path)
                && !path.starts_with('~')
            {
                return Err(IpcError::new(crate::ipc::error::IpcErrorCode::Unsupported,
                "The terminal's current directory could not be read. Use an absolute file path."));
            }
            resolved_cwd.map(|cwd| cwd.to_string_lossy().into_owned())
        } else {
            cwd
        };

    let guard_cwd = cwd.clone();
    crate::ipc::run_blocking(move || {
        let Ok(token) = crate::ipc::file_link::sanitize_path_token(&path) else {
            // An invalid token is refused by the launch itself.
            return Ok(());
        };
        let candidate = crate::ipc::file_link::resolve_file_link(
            token,
            guard_cwd.as_deref(),
            crate::ipc::file_link::home_dir(),
        );
        crate::ipc::file_preview_contract::ensure_remote_cache_launchable(
            &candidate,
            editor,
            remote_files_root.as_deref(),
            admitted_from_cache,
        )
    })
    .await?;
    Ok(cwd)
}

/// Live cwd of a local backend terminal session.
///
/// The implementation lives in [`crate::ipc::file_preview_contract`] so the
/// external-open path here and the read-only preview path share exactly one
/// resolution (paired-host refusal, daemon `DescribeSession`, cwd cache
/// refresh). This wrapper keeps the external launch behaviour unchanged.
async fn resolve_session_cwd(
    daemon_client: Option<&std::sync::Arc<crate::daemon::DaemonClient>>,
    session_id: &str,
) -> Result<Option<std::path::PathBuf>, IpcError> {
    crate::ipc::file_preview_contract::resolve_local_session_cwd(daemon_client, session_id).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_for_an_older_session_is_ignored_and_an_already_closed_id_is_closed() {
        let superseded = IpcError::new(
            crate::ipc::error::IpcErrorCode::Custom(BROWSER_SESSION_SUPERSEDED.into()),
            "opened again",
        );
        assert!(browser_close_outcome("b1", Err(superseded)).is_ok());
        assert!(
            browser_close_outcome("b1", Err(BrowserError::NotFound("b1".into()).into())).is_ok()
        );
        let failed = IpcError::new(crate::ipc::error::IpcErrorCode::IoError, "x");
        assert!(browser_close_outcome("b1", Err(failed)).is_err());
    }
    use super::{windows_open_request, WindowsOpenRequest};

    /// Only focus on the frame itself is forwarded to the app webview: a focused child (the
    /// webview, a Chromium pane) and no focus at all are left alone.
    #[test]
    fn only_frame_focus_is_forwarded() {
        assert!(frame_holds_focus(100, 100));
        assert!(!frame_holds_focus(200, 100));
        assert!(!frame_holds_focus(0, 100));
        assert!(!frame_holds_focus(0, 0));
    }

    /// The mixed v10-imported / v20-refused outcome: the command returns `Ok` with a positive
    /// `importedCount` **and** the named refusal, instead of dropping it and leaving only a count.
    #[test]
    fn a_mixed_import_keeps_the_app_bound_refusal_alongside_the_imported_rows() {
        use crate::browser::import::installed_cookies::{
            InstalledCookieImportError, InstalledCookieImportFailureReason,
        };

        let blocked = installed_cookie_import_block(Some(InstalledCookieImportError {
            reason: InstalledCookieImportFailureReason::AppBoundKeyRefused,
            message: "app-bound-key-refused: the browser refused its app-bound key".into(),
            hresult: Some(0x8004_A007),
            rows: Some(2),
        }))
        .expect("a named refusal is carried into the result, not dropped on the success path");
        assert_eq!(blocked.reason, "app-bound-key-refused");
        assert_eq!(
            blocked.skipped_count, 2,
            "the block names how many rows it cost"
        );
        assert_eq!(blocked.hresult.as_deref(), Some("0x8004A007"));

        let result = ImportInstalledBrowserCookiesResult {
            imported_count: 3,
            skipped_count: 2,
            blocked: Some(blocked),
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["importedCount"], 3);
        assert_eq!(json["blocked"]["reason"], "app-bound-key-refused");
        assert_eq!(json["blocked"]["skippedCount"], 2);
        assert_eq!(json["blocked"]["hresult"], "0x8004A007");

        // An import with nothing blocked keeps the original wire shape exactly.
        assert!(installed_cookie_import_block(None).is_none());
        let clean = ImportInstalledBrowserCookiesResult {
            imported_count: 3,
            skipped_count: 2,
            blocked: None,
        };
        assert_eq!(
            serde_json::to_string(&clean).unwrap(),
            r#"{"importedCount":3,"skippedCount":2}"#
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_notice_only_when_installed_engine_has_no_x_parent() {
        assert_eq!(
            wayland_engine_notice(true, false),
            Some(crate::browser::cef_engine::WAYLAND_FALLBACK_MESSAGE)
        );
        assert_eq!(wayland_engine_notice(true, true), None);
        assert_eq!(wayland_engine_notice(false, false), None);
        assert_eq!(wayland_engine_notice(false, true), None);
    }

    #[test]
    fn failed_creation_forgets_the_installed_bridge_world() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("ws-forget".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        record_session_created(&state.browser_id);
        let mut forgotten: Vec<String> = Vec::new();
        discard_failed_creation_with(&manager, &state.browser_id, |label| {
            forgotten.push(label.to_string())
        });
        assert_eq!(forgotten, vec![state.webview_label.clone()]);
        assert!(manager.get_state(&state.browser_id).is_err());
        assert!(!CREATED_SESSION_IDS
            .lock()
            .iter()
            .any(|id| id == &state.browser_id));
    }

    #[test]
    fn failed_creation_prunes_created_session_id() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("ws-prune".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        record_session_created(&state.browser_id);
        discard_failed_session(&manager, &state.browser_id);
        assert!(manager.get_state(&state.browser_id).is_err());
        assert!(
            !CREATED_SESSION_IDS
                .lock()
                .iter()
                .any(|id| id == &state.browser_id),
            "a session whose creation failed must not stay in CREATED_SESSION_IDS"
        );
    }

    #[test]
    fn session_removed_during_install_discards_the_webview() {
        let manager = BrowserManager::new();
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("ws-install-race".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let mut discarded = 0;
        assert!(discard_if_abandoned_after_install(
            || manager.get_state(&state.browser_id).is_ok(),
            || discarded += 1,
        )
        .is_ok());
        assert_eq!(discarded, 0, "a live session keeps its webview");
        // The timed-out async side removes the session while install runs.
        manager.remove_session(&state.browser_id);
        let outcome = discard_if_abandoned_after_install(
            || manager.get_state(&state.browser_id).is_ok(),
            || discarded += 1,
        );
        assert!(outcome.unwrap_err().contains("abandoned"));
        assert_eq!(
            discarded, 1,
            "an abandoned session must close and forget its webview"
        );
    }

    #[test]
    fn timed_out_creation_queues_a_close_of_its_webview_before_discarding() {
        let calls = std::cell::RefCell::new(Vec::<String>::new());
        discard_timed_out_creation_with(
            "browser-label-1",
            "browser-id-1",
            || calls.borrow_mut().push("discard".into()),
            |label, browser_id| {
                calls
                    .borrow_mut()
                    .push(format!("close {label} {browser_id}"))
            },
        );
        assert_eq!(
            calls.into_inner(),
            vec![
                "close browser-label-1 browser-id-1".to_string(),
                "discard".to_string()
            ],
            "a timed-out creation must queue its webview close before it drops the session"
        );
    }

    // The seam tests above cannot reach the main-thread creation path, so pin its wiring
    // in source: every error exit after the queue discards the installed bridge, the
    // timeout exit also closes the webview, and the closure re-checks the session after
    // install and, when it is gone, closes the child and forgets its bridge state.
    #[test]
    fn creation_error_exits_discard_the_installed_bridge() {
        // Normalise line endings: a Windows checkout with core.autocrlf has CRLF sources.
        let source = include_str!("browser.rs").replace("\r\n", "\n");
        let source = source.as_str();
        let tests_at = source.find(&["mod ", "tests {"].concat()).unwrap();
        let start = source.find("match run_result {").unwrap();
        let end = start
            + source[start..]
                .find("if let Some(link) = opener.as_ref()")
                .unwrap();
        assert!(end < tests_at);
        let exits: Vec<&str> = source[start..end]
            .split("return Err(BrowserError::CreateFailed(")
            .collect();
        assert_eq!(
            exits.len(),
            5,
            "expected three CreateFailed exits after the queue and one for a missing main window"
        );
        let discards = [
            "discard_failed_creation(app, manager, &state.browser_id);",
            "discard_timed_out_creation(app, manager, &state);",
            "discard_failed_creation(app, manager, &state.browser_id);",
            "discard_failed_session(manager, &state.browser_id);",
        ];
        for (before, discard) in exits[..4].iter().zip(discards) {
            assert!(
                before.trim_end().ends_with(discard),
                "a creation error exit must call {discard} first"
            );
        }
        let closure = &source[source.find("let bridge_kind =").unwrap()..start];
        let install = closure
            .find("set_trusted_bridge(&browser_id, bridge_kind)")
            .unwrap();
        let recheck = closure.find("discard_if_abandoned_after_install(").unwrap();
        assert!(
            install < recheck,
            "the session must be re-checked after the bridge install"
        );
        let discard_body = &closure[recheck..];
        let discard_body = &discard_body[..discard_body.find("break 'kept Err(message);").unwrap()];
        for call in [
            "let _ = child.close();",
            "crate::browser::bridge::forget_webview(child.app_handle(), &label);",
            "#[cfg(target_os = \"windows\")]\n                                    crate::browser::bridge::windows::forget_webview(&label);",
        ] {
            assert!(
                discard_body.contains(call),
                "the post-install discard must run: {call}"
            );
        }
        // The timeout exit hands the close to the main thread, and the close releases the
        // Linux overlay entry and Windows bridge world before closing the webview.
        let fn_body = |name: &str| {
            let at = source
                .find(&["fn ", name, "<R: tauri::Runtime>("].concat())
                .unwrap();
            assert!(at < tests_at);
            let body = &source[at..];
            &body[..body.find("\n}\n").unwrap()]
        };
        let timed_out = fn_body("discard_timed_out_creation");
        let hop = timed_out.find("app.run_on_main_thread(move || {").unwrap();
        let hop_body = &timed_out[hop..];
        let hop_body = &hop_body[..hop_body.find("});").unwrap()];
        assert!(
            hop_body.contains("close_abandoned_webview(&handle, &webview_label, &browser_id);"),
            "the timed-out close must run close_abandoned_webview inside run_on_main_thread"
        );
        let close = fn_body("close_abandoned_webview");
        let mut last = 0;
        for call in [
            "#[cfg(target_os = \"linux\")]\n    {\n        let _ = crate::browser::linux::implementation::detach_child(browser_id);",
            "#[cfg(target_os = \"windows\")]\n    crate::browser::bridge::windows::forget_webview(webview_label);",
            "if let Some(webview) = app.get_webview(webview_label) {\n        let _ = webview.close();",
        ] {
            let at = close.find(call).unwrap_or_else(|| panic!("close_abandoned_webview must run: {call}"));
            assert!(at >= last, "close_abandoned_webview must release before it closes: {call}");
            last = at;
        }
    }

    #[test]
    fn external_open_propagates_failure() {
        for failure in 0..=32 {
            assert!(super::shell_execute_result(failure).is_err());
        }
        assert!(super::shell_execute_result(33).is_ok());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn system_opener_falls_back_when_the_first_program_is_missing() {
        let target = std::ffi::OsStr::new("https://example.test/");
        let missing = "ferryx-test-opener-that-does-not-exist";
        let no_args: &[&str] = &[];
        let falls_back: &[(&str, &[&str])] = &[(missing, no_args), ("true", no_args)];
        let failed_first: &[(&str, &[&str])] = &[("false", no_args), ("true", no_args)];
        let only_missing: &[(&str, &[&str])] = &[(missing, no_args)];
        assert!(super::open_with_first_available(falls_back, target).is_ok());
        // A program that ran and failed is reported, never skipped for the next one.
        assert!(super::open_with_first_available(failed_first, target).is_err());
        assert!(super::open_with_first_available(only_missing, target).is_err());
    }

    #[test]
    fn windows_keypress_sends_the_cdp_key_events_in_order() {
        // Literal CDP params, so the test fails if the message builder and the event builder
        // drift together (both used to share one implementation).
        let enter = super::parse_keypress("Enter").unwrap();
        let sent: Vec<(&str, serde_json::Value)> =
            crate::browser::agent::trusted_input::windows::messages(
                &crate::browser::agent::trusted_input::Step::Key(enter),
            )
            .into_iter()
            .map(|(method, params)| (method, serde_json::from_str(&params).unwrap()))
            .collect();
        assert_eq!(
            sent,
            vec![
                (
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyDown", "key": "Enter", "windowsVirtualKeyCode": 13,
                        "modifiers": 0, "text": "\r", "unmodifiedText": "\r",
                    }),
                ),
                (
                    "Input.dispatchKeyEvent",
                    serde_json::json!({
                        "type": "keyUp", "key": "Enter", "windowsVirtualKeyCode": 13, "modifiers": 0,
                    }),
                ),
            ]
        );
        // A shortcut types nothing: the key goes down raw.
        let select_all = super::parse_keypress("Control+a").unwrap();
        let down: serde_json::Value = serde_json::from_str(
            &crate::browser::agent::trusted_input::windows::messages(
                &crate::browser::agent::trusted_input::Step::Key(select_all),
            )[0]
            .1,
        )
        .unwrap();
        assert_eq!(down["type"], "rawKeyDown");
        assert_eq!(down["windowsVirtualKeyCode"], 65);
        assert!(down.get("text").is_none());
    }

    #[test]
    fn a_forwarded_snapshot_runs_text_mode_only_when_asked() {
        assert!(super::remote_snapshot_is_text(Some(
            &serde_json::json!({ "mode": "text" })
        )));
        assert!(!super::remote_snapshot_is_text(Some(
            &serde_json::json!({ "mode": "elements" })
        )));
        assert!(!super::remote_snapshot_is_text(None));
    }

    #[test]
    fn the_app_theme_picks_the_webview_colour_scheme() {
        use super::{webview_color_scheme, WebviewColorScheme};
        use crate::browser::model::BrowserAppearance;
        let look = |dark, system| BrowserAppearance {
            dark,
            system,
            background: None,
        };
        assert_eq!(
            webview_color_scheme(&look(true, false)),
            WebviewColorScheme::Dark
        );
        assert_eq!(
            webview_color_scheme(&look(false, false)),
            WebviewColorScheme::Light
        );
        // "system" follows the OS whatever the scheme was when it was pushed.
        assert_eq!(
            webview_color_scheme(&look(true, true)),
            WebviewColorScheme::System
        );
        assert_eq!(
            webview_color_scheme(&look(false, true)),
            WebviewColorScheme::System
        );
        // A UI older than the field sends no `system` and keeps the pinned scheme.
        let legacy: BrowserAppearance =
            serde_json::from_value(serde_json::json!({ "dark": true, "background": "#000000" }))
                .unwrap();
        assert_eq!(webview_color_scheme(&legacy), WebviewColorScheme::Dark);
    }

    /// F_theme r2 D3: on Linux "system" hands GTK the OS scheme, never `None` (which tao turns
    /// into prefer-dark off, so a portal-dark desktop rendered pages light).
    #[test]
    fn system_theme_gives_gtk_the_os_scheme_instead_of_forcing_light() {
        use super::{gtk_window_theme, WebviewColorScheme};
        assert_eq!(
            gtk_window_theme(WebviewColorScheme::System, || Some(tauri::Theme::Dark)),
            Some(tauri::Theme::Dark)
        );
        assert_eq!(
            gtk_window_theme(WebviewColorScheme::System, || Some(tauri::Theme::Light)),
            Some(tauri::Theme::Light)
        );
        // A pinned app theme never asks the OS.
        let unasked = || -> Option<tauri::Theme> { panic!("a pinned theme read the OS scheme") };
        assert_eq!(
            gtk_window_theme(WebviewColorScheme::Dark, unasked),
            Some(tauri::Theme::Dark)
        );
        assert_eq!(
            gtk_window_theme(WebviewColorScheme::Light, unasked),
            Some(tauri::Theme::Light)
        );
    }

    /// F_theme r3 new 2: "system" clears the pin before reading the portal scheme, and a repeat
    /// of the same push leaves GTK alone (the clear would flip prefer-dark and re-trigger it).
    #[test]
    fn gtk_theme_clears_the_pin_once_per_scheme_change() {
        use super::{apply_gtk_theme, GtkThemeTarget, WebviewColorScheme};
        #[derive(Debug, PartialEq)]
        enum Call {
            Pin(Option<tauri::Theme>),
            ReadOs,
        }
        struct Recorder(std::cell::RefCell<Vec<Call>>);
        impl GtkThemeTarget for Recorder {
            fn pin_theme(&self, theme: Option<tauri::Theme>) {
                self.0.borrow_mut().push(Call::Pin(theme));
            }
            fn os_theme(&self) -> Option<tauri::Theme> {
                self.0.borrow_mut().push(Call::ReadOs);
                Some(tauri::Theme::Dark)
            }
        }
        let window = Recorder(Default::default());
        let last = parking_lot::Mutex::new(None);

        assert!(apply_gtk_theme(&window, &last, WebviewColorScheme::System));
        assert_eq!(
            window.0.take(),
            vec![
                Call::Pin(None),
                Call::ReadOs,
                Call::Pin(Some(tauri::Theme::Dark))
            ],
            "the pin is cleared before the portal scheme is read"
        );
        assert!(!apply_gtk_theme(&window, &last, WebviewColorScheme::System));
        assert_eq!(
            window.0.take(),
            vec![],
            "a repeated System push must not touch GTK"
        );

        assert!(apply_gtk_theme(&window, &last, WebviewColorScheme::Light));
        assert_eq!(window.0.take(), vec![Call::Pin(Some(tauri::Theme::Light))]);
        // F_theme r4 new 1: an OS change may have rewritten prefer-dark under the pin (tao's
        // portal listener), so a repeated Light push re-pins instead of trusting the memo.
        assert!(apply_gtk_theme(&window, &last, WebviewColorScheme::Light));
        assert_eq!(window.0.take(), vec![Call::Pin(Some(tauri::Theme::Light))]);
        assert!(apply_gtk_theme(&window, &last, WebviewColorScheme::System));
        assert_eq!(window.0.take().first(), Some(&Call::Pin(None)));
    }

    #[test]
    fn theme_backgrounds_parse_as_opaque_colours() {
        assert_eq!(
            super::parse_hex_color("#23262d"),
            Some(tauri::window::Color(0x23, 0x26, 0x2d, 255))
        );
        assert_eq!(
            super::parse_hex_color(" #FFFFFF "),
            Some(tauri::window::Color(255, 255, 255, 255))
        );
        assert_eq!(super::parse_hex_color("23262d"), None);
        assert_eq!(super::parse_hex_color("#fff"), None);
        assert_eq!(super::parse_hex_color("#gg0000"), None);
    }

    #[test]
    fn external_scheme_confirm_takes_only_the_offered_link() {
        let app = tauri::test::mock_app();
        let manager = BrowserManager::new();
        super::offer_new_window(
            app.handle(),
            &manager,
            "offer-tab",
            "mailto:a@b.test",
            crate::browser::model::BrowserSchemeKind::External,
        );
        assert!(!manager.take_new_window_offer("other-tab", "mailto:a@b.test"));
        assert!(!manager.take_new_window_offer("offer-tab", "zoommtg://x"));
        assert!(manager.take_new_window_offer("offer-tab", "mailto:a@b.test"));
        assert!(!manager.take_new_window_offer("offer-tab", "mailto:a@b.test"));
        assert!(super::is_external_scheme_target("mailto:a@b.test"));
        assert!(!super::is_external_scheme_target("https://a.test/"));
        assert!(!super::is_external_scheme_target("about:blank"));
    }

    #[test]
    fn webview2_private_profile_minimum_matches_the_documented_runtime() {
        use super::webview2_version_is_below_private_profile_minimum as below_minimum;

        assert!(below_minimum("100.0.1185.39"));
        assert!(below_minimum("101.0.1210.38"));
        assert!(!below_minimum("101.0.1210.39"));
        assert!(!below_minimum("120.0.2210.91"));
        // A version that cannot be parsed cannot be confirmed as new enough.
        assert!(below_minimum("unknown"));
    }

    #[test]
    fn external_open_preserves_target_without_shell() {
        for target in [
            "https://example.test/?a=1&b=2",
            "C:\\QA\\two words & notes.txt",
        ] {
            assert_eq!(
                windows_open_request(target),
                WindowsOpenRequest::ShellExecute { target }
            );
        }
    }

    #[test]
    fn keep_or_discard_fresh_webview_covers_both_branches() {
        use super::keep_or_discard_fresh_webview;

        // Session still present: keep the webview, no error.
        assert!(keep_or_discard_fresh_webview(true).is_ok());

        // Session removed by the timed-out async side: discard, with an
        // error describing the abandoned creation.
        let discarded = keep_or_discard_fresh_webview(false);
        assert!(discarded.is_err());
        assert!(discarded.unwrap_err().contains("session was abandoned"));
    }

    /// Todo 32: WebView2 refuses the creation-time focus move with E_INVALIDARG while the host
    /// window is minimized, so a tab opened then must be created without focus.
    #[test]
    fn a_minimized_host_creates_the_tab_webview_without_focus() {
        use super::focus_new_webview;

        assert!(!focus_new_webview(true));
        assert!(focus_new_webview(false));
    }

    /// Todo 32: a handle whose webview the engine failed to create answers no bounds query;
    /// creation must then fail instead of reporting a dead tab as opened.
    #[test]
    fn a_tab_whose_webview_the_engine_did_not_create_is_not_reported_created() {
        use super::check_created_webview;

        assert!(check_created_webview(Ok::<_, tauri::Error>(())).is_ok());
        let dead = check_created_webview(Err::<(), _>(tauri::Error::FailedToReceiveMessage))
            .expect_err("a dead webview handle must fail the creation");
        assert!(dead.contains("did not create"), "{dead}");
    }

    #[tokio::test]
    async fn test_cmd_open_file_path_rejects_nonexistent_file() {
        let error = super::open_file_path_request(
            None,
            "/nonexistent/file/path/that/does/not/exist.txt".to_string(),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .expect_err("missing paths must error, never report a silent false");
        assert_eq!(error.code, crate::ipc::error::IpcErrorCode::InvalidPath);
    }

    #[test]
    fn test_cmd_open_file_path_resolves_relative_with_cwd() {
        use crate::ipc::file_link::resolve_file_link;
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        // Test the production resolver, not the user's default application.
        let resolved = resolve_file_link("Cargo.toml", Some(manifest_dir), None);
        assert_eq!(
            resolved,
            std::path::Path::new(manifest_dir).join("Cargo.toml")
        );
        assert!(resolved.is_file());
    }

    #[test]
    fn wait_deadline_clamps_huge_timeouts_without_overflow() {
        let now = tokio::time::Instant::now();
        assert_eq!(
            wait_deadline(now, Some(std::time::Duration::MAX)),
            now + MAX_WAIT_TIMEOUT
        );
        assert_eq!(
            wait_deadline(now, Some(std::time::Duration::from_millis(u64::MAX))),
            now + MAX_WAIT_TIMEOUT
        );
        assert_eq!(wait_deadline(now, None), now + DEFAULT_WAIT_TIMEOUT);
        assert_eq!(
            wait_deadline(now, Some(std::time::Duration::from_secs(2))),
            now + std::time::Duration::from_secs(2)
        );
    }

    #[test]
    fn test_build_wait_condition_script() {
        use crate::browser::model::BrowserWaitCondition;

        let s = build_wait_condition_script(&BrowserWaitCondition::Selector {
            selector: "#my-id".into(),
        });
        assert!(s.contains("document.querySelector"));

        let t = build_wait_condition_script(&BrowserWaitCondition::Text {
            text: "Loaded".into(),
        });
        assert!(t.contains("innerText.includes"));

        let u = build_wait_condition_script(&BrowserWaitCondition::UrlContains {
            fragment: "/done".into(),
        });
        assert!(u.contains("location.href.includes"));

        let lc = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "complete".into(),
        });
        assert!(lc.contains("document.readyState"));

        let li = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "interactive".into(),
        });
        assert!(li.contains("interactive"));
        assert!(li.contains("complete"));

        let f = build_wait_condition_script(&BrowserWaitCondition::Function {
            script: "1 + 1 === 2".into(),
        });
        assert!(f.contains("eval"));
    }

    #[test]
    fn test_build_wait_condition_script_load_and_domcontentloaded_states() {
        // RED mutation: omit mapping "load" to "complete" or "domcontentloaded" to interactive-or-complete,
        // leaving them to fall through to literal document.readyState === "load" / "domcontentloaded".
        use crate::browser::model::BrowserWaitCondition;

        let load_script = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "load".into(),
        });
        assert!(
            load_script.contains(r#"document.readyState === "complete""#),
            r#"script for "load" must check document.readyState === "complete", got: {load_script}"#
        );
        assert!(
            !load_script.contains(r#"document.readyState === "load""#),
            r#"script for "load" must never check impossible document.readyState === "load""#
        );

        let dcl_script = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "domcontentloaded".into(),
        });
        assert!(
            dcl_script.contains(
                r#"document.readyState === "interactive" || document.readyState === "complete""#
            ),
            r#"script for "domcontentloaded" must check interactive or complete, got: {dcl_script}"#
        );
        assert!(
            !dcl_script.contains(r#"document.readyState === "domcontentloaded""#),
            r#"script for "domcontentloaded" must never check impossible document.readyState === "domcontentloaded""#
        );

        let upper_load = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "LOAD".into(),
        });
        assert!(upper_load.contains(r#"document.readyState === "complete""#));

        let upper_dcl = build_wait_condition_script(&BrowserWaitCondition::LoadState {
            state: "DOMContentLoaded".into(),
        });
        assert!(upper_dcl.contains(
            r#"document.readyState === "interactive" || document.readyState === "complete""#
        ));
    }

    #[test]
    fn test_truncate_eval_result() {
        let short = "small string".to_string();
        let (res, truncated) = truncate_eval_result(short.clone());
        assert_eq!(res, short);
        assert!(!truncated);

        // Unicode multibyte character repeat: 30_000 3-byte characters = 90_000 bytes
        let long = "中".repeat(30_000);
        let (res, truncated) = truncate_eval_result(long);
        assert!(truncated);
        assert!(res.len() <= 65536);
        assert!(std::str::from_utf8(res.as_bytes()).is_ok());
    }

    #[test]
    fn cookie_matches_url_like_a_browser_sends_it() {
        let matches = |cookie: &str, url: &str| {
            cookie_matches_url(
                &cookie::Cookie::parse(cookie).unwrap(),
                &tauri::Url::parse(url).unwrap(),
            )
        };
        // An IP host: wry's own filter lists nothing here (`url.domain()` is None).
        assert!(matches(
            "s=1; Domain=127.0.0.1; Path=/; HttpOnly",
            "http://127.0.0.1:8080/app"
        ));
        assert!(!matches(
            "s=1; Domain=127.0.0.2; Path=/",
            "http://127.0.0.1/"
        ));
        assert!(matches("s=1; Domain=::1; Path=/", "http://[::1]:3000/"));
        // A store cookie for this host, `HttpOnly` or not; any other host gets none of it. The
        // dot wry strips is not visible here, so a cookie stored for the parent domain is
        // left out on a subdomain rather than sending a host-only one there.
        assert!(matches(
            "s=1; Domain=example.com; Path=/",
            "https://example.com/"
        ));
        assert!(matches(
            "s=1; Domain=.example.com; Path=/",
            "https://Example.com/x"
        ));
        assert!(matches(
            "s=1; Domain=example.com; Path=/",
            "https://example.com./"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/",
            "https://app.example.com/"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/",
            "https://badexample.com/"
        ));
        assert!(!matches(
            "s=1; Domain=app.example.com; Path=/",
            "https://example.com/"
        ));
        assert!(!matches("s=1; Path=/", "https://example.com/"));
        // Path prefixes match on a segment boundary.
        assert!(matches(
            "s=1; Domain=example.com; Path=/docs",
            "https://example.com/docs/a"
        ));
        assert!(matches(
            "s=1; Domain=example.com; Path=/docs/",
            "https://example.com/docs/a"
        ));
        assert!(!matches(
            "s=1; Domain=example.com; Path=/docs",
            "https://example.com/docsx"
        ));
        // Secure goes to https and loopback only.
        assert!(!matches(
            "s=1; Domain=example.com; Path=/; Secure",
            "http://example.com/"
        ));
        assert!(matches(
            "s=1; Domain=example.com; Path=/; Secure",
            "https://example.com/"
        ));
        assert!(matches(
            "s=1; Domain=127.0.0.1; Path=/; Secure",
            "http://127.0.0.1/"
        ));
        assert!(matches(
            "s=1; Domain=localhost; Path=/; Secure",
            "http://localhost:5173/"
        ));
    }

    #[test]
    fn test_cookie_parse_and_script() {
        let raw = "a=1; b=2; c=3";
        let parsed = parse_document_cookie(raw);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "a");
        assert_eq!(parsed[0].value, "1");

        let get_script = build_cookie_script("get", None, None, None, None).unwrap();
        assert!(get_script.contains("document.cookie"));

        let set_script =
            build_cookie_script("set", Some("k"), Some("v"), Some("example.com"), Some("/"))
                .unwrap();
        assert!(set_script.contains("document.cookie ="));
        assert!(set_script.contains("k=v"));
        assert!(set_script.contains("domain=example.com"));

        let clear_script = build_cookie_script("clear", Some("k"), None, None, None).unwrap();
        assert!(clear_script.contains("Max-Age=0") || clear_script.contains("expires="));
    }

    #[test]
    fn cookie_script_rejects_attribute_injection() {
        assert!(
            build_cookie_script("set", Some("k"), Some("v; domain=.evil.test"), None, None)
                .is_err()
        );
        assert!(build_cookie_script("set", Some("k; path=/"), Some("v"), None, None).is_err());
        assert!(build_cookie_script("set", Some("k"), Some("v\r\nX"), None, None).is_err());
        assert!(
            build_cookie_script("set", Some("k"), Some("v"), Some("a.com; secure"), None).is_err()
        );
        assert!(build_cookie_script("clear", Some("k"), None, None, Some("/; domain=x")).is_err());
        assert!(build_cookie_script("set", Some("k"), Some("a=b"), None, None).is_ok());
    }

    #[test]
    fn cookie_get_filter_ignores_action_case() {
        let entries = parse_document_cookie(r#""a=1; b=2""#);
        assert_eq!(entries.len(), 2);
        let filtered = filter_cookie_entries("GET", Some("b"), entries.clone());
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "b");
        assert_eq!(filter_cookie_entries("set", Some("b"), entries).len(), 2);
    }

    #[test]
    fn test_storage_script() {
        let script = |kind, action, key, value| {
            build_storage_script_extended(kind, action, key, value, false, None, None)
        };
        let get_s = script("local", "get", Some("key1"), None).unwrap();
        assert!(get_s.contains("localStorage.getItem"));

        let set_s = script("session", "set", Some("key2"), Some("val2")).unwrap();
        assert!(set_s.contains("sessionStorage.setItem"));

        let clear_k = script("local", "clear", Some("key1"), None).unwrap();
        assert!(clear_k.contains("localStorage.removeItem"));

        let clear_all = script("local", "clear", None, None).unwrap();
        assert!(clear_all.contains("localStorage.clear"));
    }

    #[test]
    fn test_storage_script_extended_all_and_scope() {
        let clear_all =
            build_storage_script_extended("local", "clear", None, None, true, None, None).unwrap();
        assert!(clear_all.contains("localStorage.clear"));

        let clear_domain = build_storage_script_extended(
            "local",
            "clear",
            None,
            None,
            false,
            None,
            Some("example.com"),
        )
        .unwrap();
        assert!(
            !clear_domain.contains("location.hostname.includes"),
            "a domain scope must not match by substring"
        );
        assert!(clear_domain.contains(r#"h === d || h.endsWith("." + d)"#));
        assert!(clear_domain.contains(r#""example.com""#));
        let dotted = build_storage_script_extended(
            "local",
            "clear",
            None,
            None,
            false,
            None,
            Some(".Example.COM"),
        )
        .unwrap();
        assert!(dotted.contains(r#""example.com""#));

        let clear_url = build_storage_script_extended(
            "session",
            "clear",
            None,
            None,
            false,
            Some("https://example.com/app"),
            None,
        )
        .unwrap();
        assert!(clear_url.contains("location.href.includes"));
        assert!(clear_url.contains("sessionStorage.clear"));
    }

    #[test]
    fn test_storage_script_extended_rejects_key_with_all() {
        let err =
            build_storage_script_extended("local", "clear", Some("mykey"), None, true, None, None)
                .expect_err("cannot specify both key and --all");
        assert!(err.contains("cannot specify both key and --all"));
    }

    #[test]
    fn test_browser_persistent_state_round_trip() {
        let mut local = std::collections::BTreeMap::new();
        local.insert("auth_token".to_string(), "xyz123".to_string());
        local.insert("theme".to_string(), "dark".to_string());

        let mut session = std::collections::BTreeMap::new();
        session.insert("draft_id".to_string(), "d-99".to_string());

        let state = BrowserPersistentState {
            version: 2,
            browser_id: "browser-test-1".into(),
            url: "https://example.com/dashboard".into(),
            cookies: vec![crate::browser::state_cookies::PersistedCookie {
                name: "session".into(),
                value: "abc".into(),
                domain: Some("example.com".into()),
                path: Some("/".into()),
                expires_unix: Some(1_900_000_000),
                secure: true,
                http_only: true,
                same_site: Some("lax".into()),
            }],
            local_storage: local,
            session_storage: session,
        };

        let json = serde_json::to_string(&state).unwrap();
        let parsed: BrowserPersistentState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, state);
    }

    #[test]
    fn test_browser_persistent_state_backward_compatibility() {
        let old_json = r#"{
            "version": 1,
            "browserId": "browser-legacy-1",
            "url": "https://example.com/login",
            "cookies": [
                { "name": "legacy_sid", "value": "old-val-123" }
            ],
            "localStorage": { "pref": "light" },
            "sessionStorage": {}
        }"#;

        let parsed: BrowserPersistentState = serde_json::from_str(old_json).unwrap();
        assert_eq!(parsed.version, 1);
        assert_eq!(parsed.browser_id, "browser-legacy-1");
        assert_eq!(parsed.cookies.len(), 1);
        assert_eq!(parsed.cookies[0].name, "legacy_sid");
        assert_eq!(parsed.cookies[0].value, "old-val-123");
        assert_eq!(parsed.cookies[0].path.as_deref(), Some("/"));
        assert!(!parsed.cookies[0].secure);
        assert!(!parsed.cookies[0].http_only);
    }

    #[test]
    fn test_persisted_cookie_from_to_cookie_preserves_httponly_and_attributes() {
        use cookie::{Cookie, SameSite};
        use time::OffsetDateTime;

        let original = Cookie::build(("session_token", "secret123"))
            .domain("auth.example.com")
            .path("/auth")
            .secure(true)
            .http_only(true)
            .same_site(SameSite::Strict)
            .expires(OffsetDateTime::from_unix_timestamp(1_893_456_000).unwrap())
            .build();

        let persisted = crate::browser::state_cookies::PersistedCookie::from_cookie(&original);
        assert_eq!(persisted.name, "session_token");
        assert_eq!(persisted.value, "secret123");
        assert_eq!(persisted.domain.as_deref(), Some("auth.example.com"));
        assert_eq!(persisted.path.as_deref(), Some("/auth"));
        assert!(persisted.secure);
        assert!(persisted.http_only);
        assert_eq!(persisted.same_site.as_deref(), Some("strict"));
        assert_eq!(persisted.expires_unix, Some(1_893_456_000));

        let restored = persisted.to_cookie().unwrap();
        assert_eq!(restored.name(), "session_token");
        assert_eq!(restored.value(), "secret123");
        assert_eq!(restored.domain(), Some("auth.example.com"));
        assert_eq!(restored.path(), Some("/auth"));
        assert_eq!(restored.secure(), Some(true));
        assert_eq!(restored.http_only(), Some(true));
        assert_eq!(restored.same_site(), Some(SameSite::Strict));
    }

    #[test]
    fn test_browser_dump_state_script_contains_no_document_cookie() {
        assert!(!BROWSER_DUMP_STATE_SCRIPT.contains("document.cookie"));
    }

    #[tokio::test]
    async fn download_refused_before_registration_reports_no_record() {
        let id = uuid::Uuid::new_v4().to_string();
        let request = BrowserDownloadRequest {
            url: "http://127.0.0.1:9/file.bin".into(),
            // No file name: the target is refused before the registry takes the download.
            file_path: String::new(),
            browser_id: None,
            cookies: Some("a=b".into()),
        };
        let error = download_with_registration_signal(&request, request.cookies.as_deref(), &id)
            .await
            .expect_err("a destination without a file name must fail");
        assert_eq!(error.code, IpcErrorCode::BrowserDownloadFailed);
        assert_eq!(
            error.message,
            "Browser download failed: download destination must name a file"
        );
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "downloadRegistered": false }))
        );
        assert!(crate::browser::download::get_download(&id).is_none());
    }

    #[tokio::test]
    async fn download_failing_after_registration_reports_its_record() {
        // A local server that answers HTTP 500: the failure comes after the registry took the
        // download, and is the same on every machine (no freed-port race).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("stub addr").port();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 4096];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .expect("write 500");
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let id = uuid::Uuid::new_v4().to_string();
        let request = BrowserDownloadRequest {
            url: format!("http://127.0.0.1:{port}/file.bin"),
            file_path: dir.path().join("file.bin").to_string_lossy().into_owned(),
            browser_id: None,
            cookies: Some("a=b".into()),
        };
        let error = download_with_registration_signal(&request, request.cookies.as_deref(), &id)
            .await
            .expect_err("an HTTP 500 must fail");
        server.await.expect("stub server");
        assert_eq!(error.code, IpcErrorCode::BrowserDownloadFailed);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "downloadRegistered": true, "downloadId": id }))
        );
        let record = crate::browser::download::get_download(&id).expect("failed record kept");
        assert_eq!(
            record.status,
            crate::browser::download::DownloadStatus::Failed
        );
    }

    #[test]
    fn test_save_browser_state_fails_on_unwritable_parent() {
        // A regular file cannot be a parent directory on any OS, unlike a root-level path,
        // which Windows resolves to the current drive and happily creates.
        let dir = tempfile::tempdir().expect("tempdir");
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"x").expect("write blocker file");
        let fake_path = blocker.join("nested").join("state.json");
        let err = write_browser_state_file(&fake_path, b"{}")
            .expect_err("creating a directory under a regular file must fail");
        assert_eq!(err.code, IpcErrorCode::InternalError);
        assert!(err.message.contains("failed to create directory"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_browser_state_file_is_owner_only_and_replaces_existing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        std::fs::write(&path, b"old").expect("seed existing state");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_browser_state_file(&path, b"{\"v\":2}").expect("write state");
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"v\":2}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "state file holds session cookies and must be owner-only"
        );
    }

    #[test]
    fn storage_restore_requires_the_saved_origin() {
        assert!(same_web_origin("https://a.com/x", "https://a.com/y?q=1"));
        assert!(!same_web_origin("https://b.com/", "https://a.com/"));
        assert!(!same_web_origin("http://a.com/", "https://a.com/"));
        assert!(!same_web_origin("https://a.com:8443/", "https://a.com/"));
        assert!(!same_web_origin("about:blank", "about:blank"));
        assert!(!same_web_origin("not a url", "not a url"));
    }

    #[test]
    fn test_old_v1_load_domain_fallback() {
        let old_json = r#"{
            "version": 1,
            "browserId": "browser-legacy-1",
            "url": "https://auth.example.com:8443/login?redirect=1",
            "cookies": [
                { "name": "legacy_sid", "value": "old-val-123" }
            ],
            "localStorage": {},
            "sessionStorage": {}
        }"#;

        let parsed: BrowserPersistentState = serde_json::from_str(old_json).unwrap();
        let restored =
            prepare_restored_cookies(&parsed).expect("legacy v1 cookie restoration must succeed");
        assert_eq!(restored.len(), 1);
        let cookie = &restored[0];
        assert_eq!(cookie.name(), "legacy_sid");
        assert_eq!(cookie.value(), "old-val-123");
        assert_eq!(cookie.domain(), Some("auth.example.com"));
        assert_eq!(cookie.path(), Some("/"));
        assert_eq!(cookie.http_only(), Some(false));
        assert_eq!(cookie.secure(), Some(false));
    }

    #[test]
    fn test_old_v1_load_malformed_url_refusal() {
        let malformed_states = [
            r#"{
                "version": 1,
                "browserId": "b1",
                "url": "not-a-valid-url",
                "cookies": [{ "name": "c1", "value": "v1" }]
            }"#,
            r#"{
                "version": 1,
                "browserId": "b2",
                "url": "javascript:alert(1)",
                "cookies": [{ "name": "c2", "value": "v2" }]
            }"#,
            r#"{
                "version": 1,
                "browserId": "b3",
                "url": "",
                "cookies": [{ "name": "c3", "value": "v3" }]
            }"#,
        ];

        for raw_json in malformed_states {
            let state: BrowserPersistentState = serde_json::from_str(raw_json).unwrap();
            let err = prepare_restored_cookies(&state).expect_err(
                "cookie restoration with domainless cookie and malformed URL must fail",
            );
            assert_eq!(err.code, IpcErrorCode::InternalError);
        }
    }

    #[test]
    fn test_old_v1_load_preserves_explicit_domain_and_attributes() {
        let json = r#"{
            "version": 1,
            "browserId": "b1",
            "url": "https://example.com/login",
            "cookies": [
                {
                    "name": "explicit_cookie",
                    "value": "v_explicit",
                    "domain": "api.different.com",
                    "path": "/v1",
                    "secure": true,
                    "httpOnly": true,
                    "sameSite": "strict"
                }
            ]
        }"#;

        let state: BrowserPersistentState = serde_json::from_str(json).unwrap();
        let restored = prepare_restored_cookies(&state).unwrap();
        assert_eq!(restored.len(), 1);
        let cookie = &restored[0];
        assert_eq!(cookie.name(), "explicit_cookie");
        assert_eq!(cookie.domain(), Some("api.different.com"));
        assert_eq!(cookie.path(), Some("/v1"));
        assert_eq!(cookie.secure(), Some(true));
        assert_eq!(cookie.http_only(), Some(true));
        assert_eq!(cookie.same_site(), Some(cookie::SameSite::Strict));
    }

    #[test]
    fn test_browser_highlight_script_structure() {
        let script =
            crate::browser::picker::browser_highlight_script(".target-class", 1800).unwrap();
        assert!(script.contains(".target-class"));
        assert!(script.contains("1800"));
        assert!(script.contains("__ferryx_highlight_overlay"));
    }
}

pub fn build_wait_condition_script(
    condition: &crate::browser::model::BrowserWaitCondition,
) -> String {
    use crate::browser::model::BrowserWaitCondition;
    match condition {
        BrowserWaitCondition::Selector { selector } => {
            let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return document.querySelector({sel_json}) !== null; }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::Text { text } => {
            let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return Boolean(document.body && document.body.innerText.includes({text_json})); }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::UrlContains { fragment } => {
            let frag_json = serde_json::to_string(fragment).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return location.href.includes({frag_json}); }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::LoadState { state } => {
            if state.eq_ignore_ascii_case("interactive")
                || state.eq_ignore_ascii_case("domcontentloaded")
            {
                r#"(() => { return document.readyState === "interactive" || document.readyState === "complete"; })()"#.into()
            } else if state.eq_ignore_ascii_case("complete") || state.eq_ignore_ascii_case("load") {
                r#"(() => { return document.readyState === "complete"; })()"#.into()
            } else {
                let state_json = serde_json::to_string(state).unwrap_or_else(|_| "\"\"".into());
                format!(r#"(() => {{ return document.readyState === {state_json}; }})()"#)
            }
        }
        BrowserWaitCondition::Function { script } => {
            let script_json = serde_json::to_string(script).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{ try {{ return Boolean(eval({script_json})); }} catch (_) {{ return false; }} }})()"#
            )
        }
        BrowserWaitCondition::WithTimeout { inner, .. } => build_wait_condition_script(inner),
    }
}

pub fn parse_eval_boolean(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "true" || trimmed == "\"true\"" {
        return true;
    }
    if let Ok(b) = serde_json::from_str::<bool>(trimmed) {
        return b;
    }
    if let Ok(s) = serde_json::from_str::<String>(trimmed) {
        return s == "true";
    }
    false
}

const MAX_EVAL_BYTES: usize = 65536;

pub fn truncate_eval_result(result: String) -> (String, bool) {
    if result.len() <= MAX_EVAL_BYTES {
        (result, false)
    } else {
        let mut end = MAX_EVAL_BYTES;
        while end > 0 && !result.is_char_boundary(end) {
            end -= 1;
        }
        (result[..end].to_string(), true)
    }
}

pub fn parse_document_cookie(raw: &str) -> Vec<crate::browser::model::BrowserCookieEntry> {
    use crate::browser::model::BrowserCookieEntry;
    let unquoted = if let Ok(s) = serde_json::from_str::<String>(raw) {
        s
    } else {
        raw.to_string()
    };
    let mut entries = Vec::new();
    for part in unquoted.split(';') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, val)) = trimmed.split_once('=') {
            entries.push(BrowserCookieEntry {
                name: name.trim().to_string(),
                value: val.trim().to_string(),
            });
        }
    }
    entries
}

pub fn build_cookie_script(
    action: &str,
    name: Option<&str>,
    value: Option<&str>,
    domain: Option<&str>,
    path: Option<&str>,
) -> Result<String, String> {
    // Every part is spliced into one `document.cookie` assignment, where `;` starts a new
    // attribute: a value like `v; domain=.x` would otherwise set attributes of its own.
    fn check_cookie_part(label: &str, part: &str, extra: &[char]) -> Result<(), String> {
        match part
            .chars()
            .find(|c| *c == ';' || c.is_control() || extra.contains(c))
        {
            Some(c) => Err(format!(
                "cookie {label} contains a forbidden character {c:?}"
            )),
            None => Ok(()),
        }
    }
    if let Some(name) = name {
        check_cookie_part("name", name, &['='])?;
    }
    if let Some(value) = value {
        check_cookie_part("value", value, &[])?;
    }
    if let Some(domain) = domain {
        check_cookie_part("domain", domain, &[])?;
    }
    if let Some(path) = path {
        check_cookie_part("path", path, &[])?;
    }
    match action.to_ascii_lowercase().as_str() {
        "get" | "list" => Ok("(() => { return document.cookie; })()".to_string()),
        "set" => {
            let name = name.ok_or_else(|| "cookie name is required for set".to_string())?;
            let value = value.unwrap_or("");
            let mut cookie_str = format!("{name}={value}");
            if let Some(d) = domain {
                cookie_str.push_str(&format!("; domain={d}"));
            }
            if let Some(p) = path {
                cookie_str.push_str(&format!("; path={p}"));
            } else {
                cookie_str.push_str("; path=/");
            }
            let encoded = serde_json::to_string(&cookie_str).map_err(|e| e.to_string())?;
            Ok(format!(
                "(() => {{ document.cookie = {encoded}; return document.cookie; }})()"
            ))
        }
        "clear" | "delete" => {
            let name = name.ok_or_else(|| "cookie name is required for clear".to_string())?;
            let mut cookie_str =
                format!("{name}=; Max-Age=0; expires=Thu, 01 Jan 1970 00:00:00 GMT");
            if let Some(d) = domain {
                cookie_str.push_str(&format!("; domain={d}"));
            }
            if let Some(p) = path {
                cookie_str.push_str(&format!("; path={p}"));
            } else {
                cookie_str.push_str("; path=/");
            }
            let encoded = serde_json::to_string(&cookie_str).map_err(|e| e.to_string())?;
            Ok(format!(
                "(() => {{ document.cookie = {encoded}; return document.cookie; }})()"
            ))
        }
        other => Err(format!("unknown cookie action: {other}")),
    }
}

pub fn build_storage_script_extended(
    kind: &str,
    action: &str,
    key: Option<&str>,
    value: Option<&str>,
    clear_all: bool,
    url: Option<&str>,
    domain: Option<&str>,
) -> Result<String, String> {
    let storage_obj = match kind.to_ascii_lowercase().as_str() {
        "local" | "localstorage" => "localStorage",
        "session" | "sessionstorage" => "sessionStorage",
        _ => return Err(format!("invalid storage kind: {kind}")),
    };
    match action.to_ascii_lowercase().as_str() {
        "get" => {
            if let Some(key_str) = key {
                let key_json = serde_json::to_string(key_str).map_err(|e| e.to_string())?;
                Ok(format!(
                    "(() => {{ return {storage_obj}.getItem({key_json}); }})()"
                ))
            } else {
                Ok(format!(
                    r#"(() => {{
  const res = {{}};
  for (let i = 0; i < {storage_obj}.length; i++) {{
    const k = {storage_obj}.key(i);
    if (k !== null) res[k] = {storage_obj}.getItem(k);
  }}
  return JSON.stringify(res);
}})()"#
                ))
            }
        }
        "set" => {
            let key_str = key.ok_or_else(|| "key is required for storage set".to_string())?;
            let val_str = value.unwrap_or("");
            let key_json = serde_json::to_string(key_str).map_err(|e| e.to_string())?;
            let val_json = serde_json::to_string(val_str).map_err(|e| e.to_string())?;
            Ok(format!("(() => {{ {storage_obj}.setItem({key_json}, {val_json}); return {storage_obj}.getItem({key_json}); }})()"))
        }
        "clear" | "delete" | "remove" => {
            if clear_all && key.is_some() {
                return Err("cannot specify both key and --all for storage clear".to_string());
            }
            let u_filter = url.map(|u| serde_json::to_string(u).unwrap_or_else(|_| "\"\"".into()));
            // A domain scope matches the host itself or a subdomain of it, never any host that
            // merely contains the text (`example.com` must not match `notexample.com`).
            let d_filter = domain.map(|d| {
                let normalized = d.trim().trim_start_matches('.').to_ascii_lowercase();
                let d_json = serde_json::to_string(&normalized).unwrap_or_else(|_| "\"\"".into());
                format!(
                    "((h, d) => h === d || h.endsWith(\".\" + d))(location.hostname.toLowerCase(), {d_json})"
                )
            });

            let scope_check = match (u_filter, d_filter) {
                (Some(u), Some(d)) => {
                    format!("if (!location.href.includes({u}) || !{d}) return null;")
                }
                (Some(u), None) => format!("if (!location.href.includes({u})) return null;"),
                (None, Some(d)) => format!("if (!{d}) return null;"),
                (None, None) => "".to_string(),
            };

            if let Some(k) = key {
                let key_json = serde_json::to_string(k).map_err(|e| e.to_string())?;
                Ok(format!(
                    "(() => {{ {scope_check} {storage_obj}.removeItem({key_json}); return null; }})()"
                ))
            } else {
                Ok(format!(
                    "(() => {{ {scope_check} {storage_obj}.clear(); return null; }})()"
                ))
            }
        }
        other => Err(format!("unknown storage action: {other}")),
    }
}

pub fn parse_storage_result(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed == "null" || trimmed == "undefined" || trimmed.is_empty() {
        return None;
    }
    if let Ok(s) = serde_json::from_str::<String>(trimmed) {
        Some(s)
    } else {
        Some(trimmed.to_string())
    }
}

pub async fn eval_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    script: &str,
) -> Result<(Option<String>, bool), IpcError> {
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        let raw =
            crate::browser::agent::page::eval(app, manager, browser_id, script.to_string()).await?;
        let (truncated_str, truncated) = truncate_eval_result(raw);
        return Ok((
            (truncated_str != "undefined").then_some(truncated_str),
            truncated,
        ));
    }
    let state = manager.get_state(browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    let raw = eval_webview(webview, script.to_string()).await?;
    let (truncated_str, truncated) = truncate_eval_result(raw);
    let result = if truncated_str == "undefined" {
        None
    } else {
        Some(truncated_str)
    };
    Ok((result, truncated))
}

pub async fn wait_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    condition: crate::browser::model::BrowserWaitCondition,
) -> Result<(), IpcError> {
    let (cond, timeout) = match condition {
        crate::browser::model::BrowserWaitCondition::WithTimeout { inner, timeout_ms } => {
            (*inner, Some(std::time::Duration::from_millis(timeout_ms)))
        }
        other => (other, None),
    };
    wait_browser_session_with_timeout(app, manager, browser_id, cond, timeout).await
}

const DEFAULT_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Upper bound on a single browser wait; remote and CLI callers pass unclamped `timeoutMs`.
const MAX_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

pub(crate) fn wait_deadline(
    now: tokio::time::Instant,
    timeout: Option<std::time::Duration>,
) -> tokio::time::Instant {
    let timeout = timeout
        .unwrap_or(DEFAULT_WAIT_TIMEOUT)
        .min(MAX_WAIT_TIMEOUT);
    now.checked_add(timeout).unwrap_or(now)
}

pub async fn wait_browser_session_with_timeout<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    condition: crate::browser::model::BrowserWaitCondition,
    timeout: Option<std::time::Duration>,
) -> Result<(), IpcError> {
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        return wait_engine_tab(app, manager, browser_id, &condition, timeout).await;
    }
    let state = manager.get_state(browser_id)?;
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    let script = build_wait_condition_script(&condition);
    let deadline = wait_deadline(tokio::time::Instant::now(), timeout);
    let interval = std::time::Duration::from_millis(250);

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(IpcError::new(
                IpcErrorCode::BrowserWaitTimeout,
                "browser wait condition timed out",
            ));
        }

        let remaining = deadline - now;
        let eval_timeout = remaining.min(std::time::Duration::from_secs(5));
        match tokio::time::timeout(eval_timeout, eval_webview(webview.clone(), script.clone()))
            .await
        {
            Ok(Ok(res)) if parse_eval_boolean(&res) => return Ok(()),
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {
                // A failed or timed-out eval is retried only while the tab still exists; a
                // closed tab reports that instead of a later BROWSER_WAIT_TIMEOUT.
                let current = manager.get_state(browser_id)?;
                if app.get_webview(&current.webview_label).is_none() {
                    return Err(BrowserError::WebviewNotFound(current.webview_label).into());
                }
            }
        }

        let now_after = tokio::time::Instant::now();
        if now_after >= deadline {
            return Err(IpcError::new(
                IpcErrorCode::BrowserWaitTimeout,
                "browser wait condition timed out",
            ));
        }

        let remaining_after = deadline - now_after;
        let sleep_duration = interval.min(remaining_after);
        tokio::time::sleep(sleep_duration).await;
    }
}

pub async fn console_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    errors_only: bool,
    clear: bool,
) -> Result<Vec<crate::browser::model::BrowserConsoleEntry>, IpcError> {
    // A Chromium tab has no guest bridge: its console is captured from the first read on.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        crate::browser::agent::cef_backend::arm_console(browser_id).await?;
    }
    let script = crate::browser::guest::build_console_drain_script(clear, errors_only);
    let raw = crate::browser::agent::page::eval(app, manager, browser_id, script).await?;
    let entries = crate::browser::guest::parse_console_drain_result(&raw)
        .map_err(BrowserError::AutomationFailed)?;
    Ok(entries)
}

fn encode_browser_thumbnail(bytes: &[u8]) -> Result<String, IpcError> {
    let image = image::load_from_memory(bytes)
        .map_err(|error| BrowserError::AutomationFailed(format!("thumbnail decode: {error}")))?;
    let thumbnail = image.thumbnail(208, 120);
    let mut png = std::io::Cursor::new(Vec::new());
    thumbnail
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(|error| BrowserError::AutomationFailed(format!("thumbnail encode: {error}")))?;
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png.into_inner())
    ))
}

#[tauri::command]
pub async fn cmd_browser_capture_thumbnail<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
) -> Result<String, IpcError> {
    // The shared capture path preserves typed Unsupported refusals on other platforms.
    let snapshot = crate::browser::agent::page::capture(
        &app,
        manager.inner(),
        &browser_id,
        SnapshotOptions::png().with_bounds(208, 120),
    )
    .await?;
    encode_browser_thumbnail(&snapshot.bytes)
}

/// A page-sized still the pane shows while an app overlay hides the native page. The image only
/// ever lives in the returned data URL: a private tab must not leave a copy on disk.
#[tauri::command]
pub async fn cmd_browser_capture_still<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    width: u32,
    height: u32,
) -> Result<String, IpcError> {
    let snapshot = crate::browser::agent::page::capture(
        &app,
        manager.inner(),
        &browser_id,
        SnapshotOptions::jpeg(80).with_bounds(width, height),
    )
    .await?;
    // An engine tab picks its own format, so the type comes from the snapshot, not the request.
    use crate::browser::snapshot_source::SnapshotFormat;
    let mime = match snapshot.format {
        SnapshotFormat::Png => "image/png",
        SnapshotFormat::Jpeg { .. } => "image/jpeg",
    };
    Ok(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&snapshot.bytes)
    ))
}

#[cfg(test)]
mod thumbnail_tests {
    #[test]
    fn thumbnail_is_bounded_png_and_invalid_bytes_are_rejected() {
        use base64::Engine;
        let image = image::DynamicImage::new_rgb8(1000, 500);
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = super::encode_browser_thumbnail(png.get_ref()).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (208, 104));
        assert!(super::encode_browser_thumbnail(b"invalid").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn agent_screenshots_stay_inside_the_agent_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("agent-screenshots");
        let own = root.join("c1").join("a.png");
        super::confine_agent_screenshot(&root, &own).expect("the controller's own folder");
        assert!(own.parent().unwrap().is_dir());
        // A folder that is a link out of the root is refused.
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("c2")).unwrap();
        assert!(super::confine_agent_screenshot(&root, &root.join("c2").join("a.png")).is_err());
        // An existing file (a planted link) is never written through.
        std::fs::write(&own, b"x").unwrap();
        assert!(super::confine_agent_screenshot(&root, &own).is_err());
        // Paths outside the root are the authority's business, not this check's.
        super::confine_agent_screenshot(&root, &outside.join("b.png")).unwrap();
    }
}

/// A post-approval reshow grace for screenshots lives in `browser::snapshot_source` (the shared
/// layer above the engines), so this entry point only picks the source; see
/// `BrowserSnapshotSource::wait_post_approval_reshow` (todo 75).
pub async fn screenshot_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &std::sync::Arc<BrowserManager>,
    browser_id: &str,
    out_path: &str,
) -> Result<String, IpcError> {
    let target = crate::browser::screenshot::resolve_screenshot_path(out_path)?;
    // A path-free agent screenshot is admitted with no approval because it lands in the
    // controller's own folder; the check here is the file-system half of that promise.
    if let Some(root) = crate::browser::agent::authority::agent_screenshot_root() {
        let checked = target.clone();
        crate::ipc::run_blocking(move || confine_agent_screenshot(&root, &checked)).await?;
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        let source = crate::browser::agent::cef_backend::EngineSnapshotSource { browser_id };
        return crate::browser::screenshot::take_browser_screenshot_with_source(
            &source, browser_id, target,
        )
        .await;
    }
    let state = manager.get_state(browser_id)?;
    crate::browser::screenshot::take_browser_screenshot_with_reshow(
        app,
        &state.webview_label,
        out_path,
        manager.clone(),
        browser_id,
    )
    .await
}

/// For a target under the agent screenshot root: creates its folder owner-only and refuses it
/// when the folder, once symlinks are resolved, is not inside the root, or when the file
/// already exists (a planted link would redirect the write). Other targets pass untouched.
pub(crate) fn confine_agent_screenshot(
    root: &std::path::Path,
    target: &std::path::Path,
) -> Result<(), IpcError> {
    if !target.starts_with(root) {
        return Ok(());
    }
    let refuse = |why: String| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("agent screenshot path {} {why}", target.display()),
        )
    };
    let parent = target
        .parent()
        .ok_or_else(|| refuse("has no folder".into()))?;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .map_err(|error| refuse(format!("cannot be created: {error}")))?;
    let real_root =
        std::fs::canonicalize(root).map_err(|error| refuse(format!("has no root: {error}")))?;
    let real_parent = std::fs::canonicalize(parent)
        .map_err(|error| refuse(format!("cannot be resolved: {error}")))?;
    if !real_parent.starts_with(&real_root) {
        return Err(refuse("leaves the agent screenshot folder".into()));
    }
    if std::fs::symlink_metadata(target).is_ok() {
        return Err(refuse("already exists".into()));
    }
    Ok(())
}

/// `wait` for a Chromium engine tab: the same condition scripts, evaluated over the engine's
/// DevTools API until true or the deadline. Like the webview path it re-evaluates on a short
/// interval, because a page condition has no event to subscribe to.
async fn wait_engine_tab<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    condition: &crate::browser::model::BrowserWaitCondition,
    timeout: Option<std::time::Duration>,
) -> Result<(), IpcError> {
    let script = build_wait_condition_script(condition);
    let deadline = wait_deadline(tokio::time::Instant::now(), timeout);
    let interval = std::time::Duration::from_millis(250);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(IpcError::new(
                IpcErrorCode::BrowserWaitTimeout,
                "browser wait condition timed out",
            ));
        }
        match crate::browser::agent::page::eval(app, manager, browser_id, script.clone()).await {
            Ok(raw) if parse_eval_boolean(&raw) => return Ok(()),
            Ok(_) => {}
            // A closed tab ends the wait at once; a navigating page is retried.
            Err(BrowserError::NotFound(id)) => return Err(BrowserError::NotFound(id).into()),
            Err(_) => {}
        }
        tokio::time::sleep(
            interval.min(deadline.saturating_duration_since(tokio::time::Instant::now())),
        )
        .await;
    }
}

pub async fn highlight_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    selector: &str,
) -> Result<crate::browser::picker::BrowserHighlightResult, IpcError> {
    highlight_browser_session_with_duration(app, manager, browser_id, selector, 2000).await
}

pub async fn highlight_browser_session_with_duration<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    selector: &str,
    duration_ms: u64,
) -> Result<crate::browser::picker::BrowserHighlightResult, IpcError> {
    if selector.trim().is_empty() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "selector cannot be empty",
        ));
    }
    let script = crate::browser::picker::browser_highlight_script(selector, duration_ms)?;
    let raw = crate::browser::agent::page::eval(app, manager, browser_id, script).await?;
    crate::browser::picker::parse_browser_highlight_callback(&raw, selector)
}

#[tauri::command]
pub async fn cmd_browser_highlight<R: tauri::Runtime>(
    app: AppHandle<R>,
    manager: State<'_, Arc<BrowserManager>>,
    browser_id: String,
    selector: String,
) -> Result<crate::browser::picker::BrowserHighlightResult, IpcError> {
    crate::browser::agent::service::desktop_touched(&browser_id);
    highlight_browser_session(&app, manager.inner(), &browser_id, &selector).await
}

pub struct BrowserCookieParams<'a> {
    pub action: &'a str,
    pub name: Option<&'a str>,
    pub value: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub path: Option<&'a str>,
}

pub async fn cookies_browser_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    params: BrowserCookieParams<'_>,
) -> Result<Vec<crate::browser::model::BrowserCookieEntry>, IpcError> {
    let BrowserCookieParams {
        action,
        name,
        value,
        domain,
        path,
    } = params;
    let state = manager.get_state(browser_id)?;
    // Built for every engine: it is also what checks the action and every cookie part.
    let script = build_cookie_script(action, name, value, domain, path)
        .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e))?;
    let reads = action.eq_ignore_ascii_case("get") || action.eq_ignore_ascii_case("list");
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if crate::browser::agent::page::is_engine_tab(browser_id) {
        use crate::browser::agent::cef_backend;
        if !reads {
            // `build_cookie_script` accepted the action, so a write always names a cookie.
            let name = name.unwrap_or_default();
            if action.eq_ignore_ascii_case("set") {
                let cookie = crate::browser::PersistedCookie {
                    name: name.to_string(),
                    value: value.unwrap_or_default().to_string(),
                    domain: domain.map(str::to_string),
                    path: path.map(str::to_string),
                    expires_unix: None,
                    secure: false,
                    http_only: false,
                    same_site: None,
                };
                cef_backend::set_cookie(browser_id, &cookie, &state.url).await?;
            } else {
                cef_backend::delete_cookie(browser_id, name, &state.url, domain, path).await?;
            }
        }
        // No urls: the cookies of the page the tab shows now, HttpOnly ones included.
        let cookies = cef_backend::cookies(browser_id, &[]).await?;
        return Ok(filter_cookie_entries(
            action,
            name,
            cookie_entries(&cookies),
        ));
    }
    let webview = app
        .get_webview(&state.webview_label)
        .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
    if !reads {
        // Writes stay page scripts: they set what the page itself could set.
        let raw = eval_webview(webview, script).await?;
        return Ok(filter_cookie_entries(
            action,
            name,
            parse_document_cookie(&raw),
        ));
    }
    // Reads come from the webview's cookie store, so HttpOnly cookies are listed too. Its
    // getter blocks on the main thread and deadlocks a synchronous command on Windows.
    let url = tauri::Url::parse(state.url.trim()).map_err(|error| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("the tab's url `{}` is not valid: {error}", state.url),
        )
    })?;
    let page_url = state.url.clone();
    let cookies = crate::ipc::run_blocking(move || {
        webview_cookies_for_url(&webview, url).map_err(|error| {
            IpcError::new(
                IpcErrorCode::InternalError,
                format!("failed to read cookies for {page_url}: {error}"),
            )
        })
    })
    .await?;
    Ok(filter_cookie_entries(
        action,
        name,
        cookie_entries(&cookies),
    ))
}

/// The name and value of each cookie a store returned; a cookie with no name is skipped, as
/// `cookie_header_from_cookies` skips it.
pub(crate) fn cookie_entries(
    cookies: &[cookie::Cookie<'static>],
) -> Vec<crate::browser::model::BrowserCookieEntry> {
    cookies
        .iter()
        .filter(|cookie| !cookie.name().trim().is_empty())
        .map(|cookie| crate::browser::model::BrowserCookieEntry {
            name: cookie.name().to_string(),
            value: cookie.value().to_string(),
        })
        .collect()
}

/// Narrows a `get`/`list` result to the named cookie. The action matches case-insensitively,
/// like `build_cookie_script`, so `GET name` filters the same way `get name` does.
pub(crate) fn filter_cookie_entries(
    action: &str,
    name: Option<&str>,
    mut entries: Vec<crate::browser::model::BrowserCookieEntry>,
) -> Vec<crate::browser::model::BrowserCookieEntry> {
    if action.eq_ignore_ascii_case("get") || action.eq_ignore_ascii_case("list") {
        if let Some(target_name) = name {
            entries.retain(|c| c.name == target_name);
        }
    }
    entries
}

pub struct BrowserStorageParams<'a> {
    pub kind: &'a str,
    pub action: &'a str,
    pub key: Option<&'a str>,
    pub value: Option<&'a str>,
    pub clear_all: bool,
    pub url: Option<&'a str>,
    pub domain: Option<&'a str>,
}

pub async fn storage_browser_session_extended<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    params: BrowserStorageParams<'_>,
) -> Result<Option<String>, IpcError> {
    let BrowserStorageParams {
        kind,
        action,
        key,
        value,
        clear_all,
        url,
        domain,
    } = params;
    let script = build_storage_script_extended(kind, action, key, value, clear_all, url, domain)
        .map_err(|e| IpcError::new(IpcErrorCode::InvalidArgument, e))?;
    let raw = crate::browser::agent::page::eval(app, manager, browser_id, script).await?;
    Ok(parse_storage_result(&raw))
}

/// Persistent state representation for saving and restoring browser state.
///
/// Cookies are saved and restored using the underlying webview cookie store
/// (`Webview::cookies()` / `Webview::set_cookie()`), preserving all attributes
/// including HttpOnly, Secure, SameSite, domain, path, and expiry.
/// Backward compatibility is retained for legacy state files containing name/value pairs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserPersistentState {
    #[serde(default = "default_state_version")]
    pub version: u32,
    pub browser_id: String,
    pub url: String,
    #[serde(default)]
    pub cookies: Vec<crate::browser::state_cookies::PersistedCookie>,
    #[serde(default)]
    pub local_storage: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub session_storage: std::collections::BTreeMap<String, String>,
}

fn default_state_version() -> u32 {
    2
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BrowserDumpResult {
    pub(crate) local_storage: std::collections::BTreeMap<String, String>,
    pub(crate) session_storage: std::collections::BTreeMap<String, String>,
}

pub const BROWSER_DUMP_STATE_SCRIPT: &str = r##"(() => {
  const local = {};
  for (let i = 0; i < localStorage.length; i++) {
    const k = localStorage.key(i);
    if (k !== null) local[k] = localStorage.getItem(k);
  }
  const session = {};
  for (let i = 0; i < sessionStorage.length; i++) {
    const k = sessionStorage.key(i);
    if (k !== null) session[k] = sessionStorage.getItem(k);
  }
  return JSON.stringify({
    localStorage: local,
    sessionStorage: session,
  });
})()"##;

pub async fn save_browser_state_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    out_path: &str,
) -> Result<String, IpcError> {
    let state = manager.get_state(browser_id)?;
    // The full cookie jar with every attribute, HttpOnly included: a Chromium tab's from the
    // engine (the page's cookies), a webview tab's through Webview::cookies(), whose getter
    // blocks on the main thread's reply, so it runs off the async workers.
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let engine_cookies = if crate::browser::agent::page::is_engine_tab(browser_id) {
        Some(crate::browser::agent::cef_backend::cookies(browser_id, &[]).await?)
    } else {
        None
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let engine_cookies: Option<Vec<cookie::Cookie<'static>>> = None;
    let raw_cookies = match engine_cookies {
        Some(cookies) => cookies,
        None => {
            let webview = app
                .get_webview(&state.webview_label)
                .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
            crate::ipc::run_blocking(move || {
                webview.cookies().map_err(|e| {
                    IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("failed to read cookies from webview: {e}"),
                    )
                })
            })
            .await?
        }
    };
    let cookies = raw_cookies
        .into_iter()
        .map(|c| crate::browser::state_cookies::PersistedCookie::from_cookie(&c))
        .collect::<Vec<_>>();

    let raw = crate::browser::agent::page::eval(
        app,
        manager,
        browser_id,
        BROWSER_DUMP_STATE_SCRIPT.to_string(),
    )
    .await?;
    let unquoted: String = serde_json::from_str(&raw).unwrap_or(raw);
    let dump: BrowserDumpResult = serde_json::from_str(&unquoted).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("failed to parse browser dump: {e}"),
        )
    })?;

    let persistent_state = BrowserPersistentState {
        version: 2,
        browser_id: browser_id.to_string(),
        url: state.url,
        cookies,
        local_storage: dump.local_storage,
        session_storage: dump.session_storage,
    };
    let json_bytes = serde_json::to_vec_pretty(&persistent_state).map_err(|e| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("failed to serialize persistent state: {e}"),
        )
    })?;

    let path = std::path::PathBuf::from(out_path);
    crate::ipc::run_blocking::<(), _>(move || write_browser_state_file(&path, &json_bytes)).await?;

    Ok(out_path.to_string())
}

pub(crate) fn write_browser_state_file(
    path: &std::path::Path,
    json_bytes: &[u8],
) -> Result<(), IpcError> {
    use std::io::Write;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("failed to create directory for state file: {e}"),
                )
            })?;
            parent
        }
        _ => std::path::Path::new("."),
    };
    let write_error = |e: std::io::Error| {
        IpcError::new(
            IpcErrorCode::InternalError,
            format!("failed to write state file '{}': {e}", path.display()),
        )
    };
    // The state holds HttpOnly session cookies: tempfile creates the file owner-only (0600 on
    // unix), and the rename publishes it complete or not at all.
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(write_error)?;
    file.write_all(json_bytes).map_err(write_error)?;
    file.persist(path).map_err(|e| write_error(e.error))?;
    Ok(())
}

pub(crate) fn prepare_restored_cookies(
    persistent_state: &BrowserPersistentState,
) -> Result<Vec<cookie::Cookie<'static>>, IpcError> {
    let mut restored = Vec::with_capacity(persistent_state.cookies.len());
    for persisted_cookie in &persistent_state.cookies {
        let cookie = persisted_cookie
            .to_cookie_for_url(&persistent_state.url)
            .map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("invalid cookie '{}' in state: {e}", persisted_cookie.name),
                )
            })?;
        restored.push(cookie);
    }
    Ok(restored)
}

pub async fn load_browser_state_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    in_path: &str,
) -> Result<(), IpcError> {
    let state = manager.get_state(browser_id)?;
    let engine_tab = crate::browser::agent::page::is_engine_tab(browser_id);
    let webview = if engine_tab {
        None
    } else {
        Some(
            app.get_webview(&state.webview_label)
                .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?,
        )
    };

    let in_path_buf = std::path::PathBuf::from(in_path);
    let content = crate::ipc::run_blocking::<String, _>(move || {
        std::fs::read_to_string(&in_path_buf).map_err(|e| {
            IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("failed to read state file '{}': {e}", in_path_buf.display()),
            )
        })
    })
    .await?;

    let persistent_state: BrowserPersistentState = serde_json::from_str(&content).map_err(|e| {
        IpcError::new(
            IpcErrorCode::ParseError,
            format!("invalid browser state JSON in '{in_path}': {e}"),
        )
    })?;

    let cookies_to_restore = prepare_restored_cookies(&persistent_state)?;
    // Web storage is written into whatever origin the tab shows now; refuse to plant one
    // site's storage into another's. Cookies carry their own domain and are unaffected.
    let has_storage =
        !persistent_state.local_storage.is_empty() || !persistent_state.session_storage.is_empty();
    if has_storage && !same_web_origin(&state.url, &persistent_state.url) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!(
                "browser state was saved on '{}' but the tab shows '{}'; open the saved origin before loading it",
                persistent_state.url, state.url
            ),
        ));
    }
    match &webview {
        Some(webview) => {
            for cookie in cookies_to_restore {
                let cookie_name = cookie.name().to_string();
                webview.set_cookie(cookie).map_err(|e| {
                    IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("failed to set cookie '{cookie_name}' in webview: {e}"),
                    )
                })?;
            }
        }
        // A Chromium tab's jar is the engine's; each cookie keeps HttpOnly and SameSite.
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        None => {
            for cookie in &persistent_state.cookies {
                crate::browser::agent::cef_backend::set_cookie(
                    browser_id,
                    cookie,
                    &persistent_state.url,
                )
                .await?;
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        None => {}
    }

    let mut script_parts = Vec::new();
    script_parts.push("(() => {".to_string());
    for (k, v) in &persistent_state.local_storage {
        let k_json = serde_json::to_string(k).unwrap_or_default();
        let v_json = serde_json::to_string(v).unwrap_or_default();
        script_parts.push(format!("localStorage.setItem({k_json}, {v_json});"));
    }
    for (k, v) in &persistent_state.session_storage {
        let k_json = serde_json::to_string(k).unwrap_or_default();
        let v_json = serde_json::to_string(v).unwrap_or_default();
        script_parts.push(format!("sessionStorage.setItem({k_json}, {v_json});"));
    }
    script_parts.push("return true;".to_string());
    script_parts.push("})()".to_string());
    let full_script = script_parts.join("\n");
    match webview {
        Some(webview) => eval_webview(webview, full_script).await?,
        None => crate::browser::agent::page::eval(app, manager, browser_id, full_script).await?,
    };
    Ok(())
}

/// Exports one desktop tab's cookies and `localStorage` strictly in memory for single-site login
/// handoff (zero files written to disk). Refuses private profiles.
pub async fn export_login_handoff_state_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) -> Result<crate::browser::login_handoff::ExportedSiteState, IpcError> {
    let state = manager.get_state(browser_id)?;
    if state.profile_id.is_private() {
        return Err(IpcError::new(
            IpcErrorCode::from_code_str(
                crate::browser::login_handoff::LOGIN_HANDOFF_PRIVATE_REFUSED,
            ),
            "private browsing profiles are refused for login handoff",
        ));
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let engine_cookies = if crate::browser::agent::page::is_engine_tab(browser_id) {
        Some(crate::browser::agent::cef_backend::cookies(browser_id, &[]).await?)
    } else {
        None
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let engine_cookies: Option<Vec<cookie::Cookie<'static>>> = None;
    let raw_cookies = match engine_cookies {
        Some(cookies) => cookies,
        None => {
            let webview = app
                .get_webview(&state.webview_label)
                .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
            crate::ipc::run_blocking(move || {
                webview.cookies().map_err(|e| {
                    IpcError::new(
                        IpcErrorCode::InternalError,
                        format!("failed to read cookies from webview: {e}"),
                    )
                })
            })
            .await?
        }
    };
    let cookies = raw_cookies
        .into_iter()
        .map(|c| crate::browser::state_cookies::PersistedCookie::from_cookie(&c))
        .collect::<Vec<_>>();

    let raw_storage = crate::browser::agent::page::eval(
        app,
        manager,
        browser_id,
        crate::browser::login_handoff::LOCAL_STORAGE_ONLY_DUMP_SCRIPT.to_string(),
    )
    .await
    .ok();
    let local_storage = raw_storage
        .as_deref()
        .and_then(|raw| {
            crate::browser::login_handoff::parse_origin_local_storage_dump(raw, &state.url)
        })
        .into_iter()
        .collect();

    Ok(crate::browser::login_handoff::ExportedSiteState {
        browser_id: state.browser_id,
        tab_id: None,
        profile_id: state.profile_id.as_str().to_string(),
        url: state.url,
        cookies,
        local_storage,
    })
}

/// Imports a verified, decrypted single-site login handoff payload into a desktop tab in the
/// exact matching `profileId`, strictly in memory (zero files written to disk).
pub async fn prepare_and_import_login_handoff_session<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    payload: &crate::browser::login_handoff::LoginHandoffPayload,
) -> Result<String, IpcError> {
    if crate::browser::login_handoff::is_private_profile_id(&payload.profile_id) {
        return Err(IpcError::new(
            IpcErrorCode::from_code_str(
                crate::browser::login_handoff::LOGIN_HANDOFF_PRIVATE_REFUSED,
            ),
            "private browsing profiles are refused for login handoff",
        ));
    }

    let existing_id = manager
        .list_sessions()
        .into_iter()
        .find(|session| {
            session.profile_id.as_str() == payload.profile_id
                && !session.profile_id.is_private()
                && (payload.tab_id.as_deref() == Some(session.browser_id.as_str())
                    || crate::browser::login_handoff::extract_registrable_domain_from_url(
                        &session.url,
                    )
                    .is_ok_and(|reg| reg == payload.registrable_domain))
        })
        .map(|session| session.browser_id);

    let browser_id = match existing_id {
        Some(id) => id,
        None => {
            let profile = crate::browser::model::BrowserProfileId::from_id(&payload.profile_id)
                .filter(|p| !p.is_private())
                .ok_or_else(|| {
                    IpcError::new(
                        IpcErrorCode::from_code_str(
                            crate::browser::login_handoff::LOGIN_HANDOFF_PRIVATE_REFUSED,
                        ),
                        "invalid or private profile for login handoff",
                    )
                })?;
            let created = create_browser_session(
                app,
                manager,
                CreateBrowserRequest {
                    browser_id: None,
                    workspace_id: None,
                    worktree_path: None,
                    url: payload.tab_url.clone(),
                    profile: Some(profile),
                    zoom_factor: None,
                    bounds: None,
                    visible: Some(false),
                },
            )
            .await?;
            created.browser_id
        }
    };

    let state = manager.get_state(&browser_id)?;
    if state.profile_id.is_private() {
        return Err(IpcError::new(
            IpcErrorCode::from_code_str(
                crate::browser::login_handoff::LOGIN_HANDOFF_PRIVATE_REFUSED,
            ),
            "private browsing profiles are refused for login handoff",
        ));
    }

    let engine_tab = crate::browser::agent::page::is_engine_tab(&browser_id);
    if engine_tab {
        #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
        for cookie in &payload.cookies {
            crate::browser::agent::cef_backend::set_cookie(&browser_id, cookie, &payload.tab_url)
                .await?;
        }
    } else {
        let webview = app
            .get_webview(&state.webview_label)
            .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
        for persisted in &payload.cookies {
            let cookie = persisted.to_cookie_for_url(&payload.tab_url).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("invalid cookie in login handoff: {e}"),
                )
            })?;
            webview.set_cookie(cookie).map_err(|e| {
                IpcError::new(
                    IpcErrorCode::InternalError,
                    format!("failed to set cookie in webview: {e}"),
                )
            })?;
        }
    }

    if !payload.local_storage.is_empty() {
        if !same_web_origin(&state.url, &payload.tab_url) {
            navigate_browser_session(app, manager, &browser_id, &payload.tab_url).await?;
        }
        let current_url = manager
            .get_state(&browser_id)
            .map(|s| s.url)
            .unwrap_or_else(|_| payload.tab_url.clone());
        if let Some(script) = crate::browser::login_handoff::build_local_storage_import_script(
            &payload.local_storage,
            &current_url,
        ) {
            if engine_tab {
                let _ = crate::browser::agent::page::eval(
                    app,
                    manager,
                    &browser_id,
                    script.as_str().to_string(),
                )
                .await;
            } else if let Some(webview) = app.get_webview(&state.webview_label) {
                let _ = eval_webview(webview, script.as_str().to_string()).await;
            }
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if engine_tab {
        let _ = crate::browser::agent::cdp_automation::network_list(&browser_id, Some(1), true)
            .await;
    }

    Ok(browser_id)
}

/// Inspects a desktop tab after reload to classify whether the handed-off login worked, was
/// refused, or remained unknown without capturing page text or secrets.
pub async fn inspect_login_handoff_after_reload<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    initial_url: &str,
    tab_id: Option<String>,
) -> crate::browser::login_handoff::ImportedReloadSummary {
    let engine_tab = crate::browser::agent::page::is_engine_tab(browser_id);
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let status_code = if engine_tab {
        crate::browser::agent::cdp_automation::network_list(browser_id, Some(32), false)
            .await
            .ok()
            .and_then(|listing| {
                listing
                    .entries
                    .into_iter()
                    .rev()
                    .find(|entry| {
                        entry.resource_type.as_deref() == Some("Document")
                            && entry.status.is_some()
                    })
                    .and_then(|entry| entry.status)
            })
    } else {
        None
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let status_code: Option<u16> = {
        let _ = engine_tab;
        None
    };

    let inspect_raw = crate::browser::agent::page::eval(
        app,
        manager,
        browser_id,
        crate::browser::login_handoff::POST_RELOAD_INSPECT_SCRIPT.to_string(),
    )
    .await
    .ok();
    let fallback_url = manager
        .get_state(browser_id)
        .map(|s| s.url)
        .unwrap_or_else(|_| initial_url.to_string());
    let (final_url, has_password_field_after_reload) = inspect_raw
        .as_deref()
        .and_then(crate::browser::login_handoff::parse_post_reload_inspection)
        .unwrap_or((fallback_url, false));

    crate::browser::login_handoff::ImportedReloadSummary {
        browser_id: Some(browser_id.to_string()),
        tab_id,
        inspection: crate::browser::login_handoff::ReloadInspection {
            initial_url: initial_url.to_string(),
            final_url,
            status_code,
            has_password_field_after_reload,
        },
    }
}

/// True when both URLs parse and share a tuple (scheme, host, port) origin. Opaque origins
/// (about:blank, data:, malformed URLs) never match.
pub(crate) fn same_web_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            let (a, b) = (a.origin(), b.origin());
            a.is_tuple() && a == b
        }
        _ => false,
    }
}

/// Trait hook for external daemon transport to execute authoritative desktop reclaim (R5-5).
/// W4-bridge owns the transport implementation; gateway/UI routes through this hook when
/// in external daemon mode.
pub trait DaemonReclaimTransport: Send + Sync {
    fn reclaim_daemon_broker<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, IpcError>> + Send + 'a>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PureGuiMode(pub bool);

pub struct ProductionDaemonReclaimTransport {
    remote_manager: Arc<crate::ipc::remote::RemoteGatewayManager>,
    daemon_client: Arc<crate::daemon::client::DaemonClient>,
}

impl ProductionDaemonReclaimTransport {
    pub fn new(
        remote_manager: Arc<crate::ipc::remote::RemoteGatewayManager>,
        daemon_client: Arc<crate::daemon::client::DaemonClient>,
    ) -> Self {
        Self {
            remote_manager,
            daemon_client,
        }
    }
}

impl DaemonReclaimTransport for ProductionDaemonReclaimTransport {
    fn reclaim_daemon_broker<'a>(
        &'a self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<u64, IpcError>> + Send + 'a>>
    {
        Box::pin(async move {
            // 1. Authoritative in-process state if present
            if let Some(state) = self.remote_manager.state() {
                let leases = state.admission_controller.reclaim_desktop_all();
                return Ok(leases.iter().map(|l| l.lease_epoch).max().unwrap_or(1));
            }

            // 2. Authoritative daemon-side reclaim: revoke control permissions & clear active selection.
            // Every failure propagates: reporting a reclaim that left a device in control is a
            // security-relevant false success. All revokes are attempted before the first error returns.
            let devices = self.daemon_client.remote_list_devices().await?;
            let mut first_error = None;
            for dev in devices {
                if dev.permission == crate::remote::DevicePermission::Control {
                    if let Err(error) = self.daemon_client.remote_revoke_device(&dev.id).await {
                        first_error.get_or_insert(error);
                    }
                }
            }
            if let Err(error) = self.daemon_client.remote_set_active_selection(None).await {
                first_error.get_or_insert(error);
            }
            if let Some(error) = first_error {
                return Err(error);
            }

            let epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1);
            Ok(epoch)
        })
    }
}

#[tauri::command]
pub async fn cmd_browser_remote_reclaim<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<u64, IpcError> {
    use tauri::{Emitter, Manager};

    let mut epoch = None;
    let mut sharing_state = None;

    // 1. Authoritative daemon-side broker when gateway state is present in-process
    if let Some(state) = app.try_state::<Arc<crate::remote::state::RemoteGatewayState>>() {
        let leases = state.admission_controller.reclaim_desktop_all();
        epoch = Some(leases.iter().map(|l| l.lease_epoch).max().unwrap_or(1));
        sharing_state = Some(state.admission_controller.sharing_registry().current());
    } else if let Some(mgr) = app.try_state::<Arc<crate::ipc::remote::RemoteGatewayManager>>() {
        if let Some(state) = mgr.state() {
            let leases = state.admission_controller.reclaim_desktop_all();
            epoch = Some(leases.iter().map(|l| l.lease_epoch).max().unwrap_or(1));
            sharing_state = Some(state.admission_controller.sharing_registry().current());
        }
    }

    // 2. In external daemon mode: route reclaim to the daemon broker via transport hook
    if epoch.is_none() {
        if let Some(transport) = app.try_state::<Arc<dyn DaemonReclaimTransport>>() {
            epoch = Some(transport.reclaim_daemon_broker().await?);
        }
    }

    // 3. Fall back to local broker only via explicit pure-GUI mode flag; reject missing transport in daemon mode (R6-5)
    let final_epoch = match epoch {
        Some(e) => {
            if let Some(broker) =
                app.try_state::<Arc<crate::browser::remote_driver::RemoteDriverBroker>>()
            {
                let _ = broker.desktop_reclaim_all();
            }
            e
        }
        None => {
            let is_pure_gui = app.try_state::<PureGuiMode>().map(|m| m.0).unwrap_or(false);
            if is_pure_gui {
                if let Some(broker) =
                    app.try_state::<Arc<crate::browser::remote_driver::RemoteDriverBroker>>()
                {
                    broker.desktop_reclaim_all()
                } else {
                    1
                }
            } else {
                return Err(IpcError::new(
                    IpcErrorCode::BrowserHostUnavailable,
                    "DaemonReclaimTransport is not available in daemon mode",
                ));
            }
        }
    };

    let state_dto = match sharing_state {
        Some(s) => crate::browser::remote_bridge_protocol::BrowserSharingState::from(&s),
        None => crate::browser::remote_bridge_protocol::BrowserSharingState::idle(),
    };
    let _ = app.emit("browser-remote-sharing", &state_dto);

    Ok(final_epoch)
}

#[tauri::command]
pub async fn cmd_browser_remote_revoke<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<u64, IpcError> {
    cmd_browser_remote_reclaim(app).await
}

/// Whether a forwarded `snapshot` asks for the text-mode observe (`params.mode == "text"`).
fn remote_snapshot_is_text(params: Option<&serde_json::Value>) -> bool {
    params
        .and_then(|params| params.get("mode"))
        .and_then(serde_json::Value::as_str)
        == Some("text")
}

pub struct GuiBrowserCommandExecutor<R: tauri::Runtime> {
    app: AppHandle<R>,
    manager: Arc<BrowserManager>,
}

impl<R: tauri::Runtime> GuiBrowserCommandExecutor<R> {
    pub fn new(app: AppHandle<R>, manager: Arc<BrowserManager>) -> Self {
        Self { app, manager }
    }
}

impl<R: tauri::Runtime> crate::remote::browser_backend::BrowserCommandExecutor
    for GuiBrowserCommandExecutor<R>
{
    fn execute<'a>(
        &'a self,
        ctx: crate::remote::browser_backend::BrowserCommandContext,
    ) -> crate::remote::browser_backend::BoxFuture<
        'a,
        Result<
            crate::remote::browser_backend::BrowserCommandResult,
            crate::remote::browser_backend::RemoteBrowserError,
        >,
    > {
        Box::pin(async move {
            use crate::browser::agent::page;
            use crate::remote::browser_backend::{BrowserCommandResult, RemoteBrowserError};

            // Only a driver (a lease holder) is an agent at work: a remote viewer's reads leave
            // the tab's dialogs to the person at the desktop.
            if ctx.lease_epoch.is_some() {
                arm_agent_dialogs(&ctx.browser_id).await;
            }

            if let Some(ref exp_gen) = ctx.document_generation {
                // A fence that cannot be parsed must refuse, never skip the check.
                let expected = exp_gen.trim().parse::<u64>().map_err(|_| {
                    RemoteBrowserError::InvalidRequest(format!(
                        "invalid documentGeneration: {exp_gen}"
                    ))
                })?;
                let st = self
                    .manager
                    .get_state(&ctx.browser_id)
                    .map_err(|_| RemoteBrowserError::NotFound(ctx.browser_id.clone()))?;
                if st.generation != expected {
                    // The page navigated; the caller's lease is untouched (not Forbidden).
                    return Err(RemoteBrowserError::StaleGeneration(format!(
                        "Document generation fencing failed: expected {expected}, current {}",
                        st.generation
                    )));
                }
            }

            match ctx.command.as_str() {
                "navigate" => {
                    let url = ctx
                        .params
                        .as_ref()
                        .and_then(|p| p.get("url").and_then(|v| v.as_str()))
                        .ok_or_else(|| {
                            RemoteBrowserError::InvalidRequest("missing url param".into())
                        })?;
                    navigate_browser_session_with_context(
                        &self.app,
                        &self.manager,
                        &ctx.browser_id,
                        url,
                        crate::browser::security::BrowserSecurityContext::Remote,
                    )
                    .await
                    .map_err(ipc_to_remote)?;
                    let state = self
                        .manager
                        .get_state(&ctx.browser_id)
                        .map_err(|_| RemoteBrowserError::NotFound(ctx.browser_id.clone()))?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::json!({
                            "browserId": state.browser_id,
                            "url": state.url,
                            "generation": state.generation.to_string(),
                        })),
                    })
                }
                "show" => {
                    // A viewer's "Show on computer" for a page the desktop is not showing (the
                    // viewer is parked while it is hidden).
                    switch_to_browser_tab(&self.app, &self.manager, &ctx.browser_id)
                        .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: None,
                    })
                }
                "back" => {
                    history_navigation(&self.app, &self.manager, &ctx.browser_id, false)
                        .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: None,
                    })
                }
                "forward" => {
                    history_navigation(&self.app, &self.manager, &ctx.browser_id, true)
                        .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: None,
                    })
                }
                "reload" => {
                    // An engine tab reloads in its engine, or is reopened when the engine gave
                    // up on it, like the desktop Reload button.
                    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
                    if reload_engine_tab(&self.app, &self.manager, &ctx.browser_id, false)
                        .await
                        .map_err(ipc_to_remote)?
                        .is_some()
                    {
                        return Ok(BrowserCommandResult {
                            success: true,
                            value: None,
                        });
                    }
                    // After a failed load the failed address is loaded again (cmd_browser_reload).
                    if let Some(url) = self
                        .manager
                        .failed_load_url(&ctx.browser_id)
                        .map_err(|e| ipc_to_remote(e.into()))?
                    {
                        navigate_browser_session_with_context(
                            &self.app,
                            &self.manager,
                            &ctx.browser_id,
                            &url,
                            crate::browser::security::BrowserSecurityContext::Remote,
                        )
                        .await
                        .map_err(ipc_to_remote)?;
                        return Ok(BrowserCommandResult {
                            success: true,
                            value: None,
                        });
                    }
                    // Resolve the webview before marking the tab loading, so a missing
                    // webview leaves no stuck `loading` state behind.
                    let label = self
                        .manager
                        .get_webview_label(&ctx.browser_id)
                        .map_err(|e| ipc_to_remote(e.into()))?;
                    let webview = self.app.get_webview(&label).ok_or_else(|| {
                        ipc_to_remote(BrowserError::WebviewNotFound(label).into())
                    })?;
                    let state = self
                        .manager
                        .begin_reload(&ctx.browser_id)
                        .map_err(|e| ipc_to_remote(e.into()))?;
                    emit_browser_state(&webview, &state);
                    if let Err(error) = webview.reload() {
                        let message = error.to_string();
                        if let Ok(error_state) = self.manager.update_navigation_state(
                            &ctx.browser_id,
                            None,
                            None,
                            Some(false),
                            None,
                            None,
                            Some(message.clone()),
                        ) {
                            emit_browser_state(&webview, &error_state);
                        }
                        return Err(RemoteBrowserError::ExecutionFailed(message));
                    }
                    Ok(BrowserCommandResult {
                        success: true,
                        value: None,
                    })
                }
                "click" => {
                    let p = ctx.params.as_ref().ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("click requires params".into())
                    })?;
                    let script = remote_click_script(&self.manager, &ctx.browser_id, p)?;
                    let res_str = page::eval(&self.app, &self.manager, &ctx.browser_id, script)
                        .await
                        .map_err(|e| ipc_to_remote(e.into()))?;
                    crate::browser::remote_input::decode_point_click_result(&res_str)
                        .map_err(point_click_decode_error_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::json!({ "clicked": true })),
                    })
                }
                "fill" => {
                    let p = ctx.params.as_ref().ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("fill requires params".into())
                    })?;

                    let script = build_fill_script(Some(&self.manager), &ctx.browser_id, p)?;
                    let res_str = page::eval(&self.app, &self.manager, &ctx.browser_id, script)
                        .await
                        .map_err(|e| ipc_to_remote(e.into()))?;
                    crate::browser::remote_input::decode_action_result(&res_str)
                        .map_err(fill_decode_error_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::json!({ "filled": true })),
                    })
                }
                "keypress" | "scroll" | "insertText" => {
                    let p = ctx.params.as_ref().ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest(format!(
                            "{} requires params",
                            ctx.command
                        ))
                    })?;
                    let script = crate::browser::remote_input::build_input_script(&ctx.command, p)
                        .map_err(|e| RemoteBrowserError::InvalidRequest(e.to_string()))?;
                    let _ = page::eval(&self.app, &self.manager, &ctx.browser_id, script)
                        .await
                        .map_err(|e| ipc_to_remote(e.into()))?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::json!({ "dispatched": true })),
                    })
                }
                "eval" => {
                    let p = ctx.params.as_ref().ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("eval requires params".into())
                    })?;
                    let script = p.get("script").and_then(|v| v.as_str()).ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("missing script in eval".into())
                    })?;
                    let (eval_res, truncated) =
                        eval_browser_session(&self.app, &self.manager, &ctx.browser_id, script)
                            .await
                            .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::json!({
                            "result": eval_res,
                            "truncated": truncated,
                        })),
                    })
                }
                "highlight" => {
                    let p = ctx.params.as_ref().ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("highlight requires params".into())
                    })?;
                    let selector = p.get("selector").and_then(|v| v.as_str()).ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("missing selector in highlight".into())
                    })?;
                    let res = highlight_browser_session(
                        &self.app,
                        &self.manager,
                        &ctx.browser_id,
                        selector,
                    )
                    .await
                    .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::to_value(&res).unwrap_or_default()),
                    })
                }
                "wait" => {
                    let p = ctx.params.as_ref().ok_or_else(|| {
                        RemoteBrowserError::InvalidRequest("wait requires params".into())
                    })?;
                    let (condition, timeout) =
                        crate::remote::browser_backend::normalize_wait_params(p)?;
                    wait_browser_session_with_timeout(
                        &self.app,
                        &self.manager,
                        &ctx.browser_id,
                        condition,
                        timeout,
                    )
                    .await
                    .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: None,
                    })
                }
                "snapshot" if remote_snapshot_is_text(ctx.params.as_ref()) => {
                    // The text-mode observe a local `snapshot --mode text` runs; its refs are
                    // recorded the same way, so a forwarded act accepts them.
                    let max_chars = ctx
                        .params
                        .as_ref()
                        .and_then(|params| params.get("maxChars"))
                        .and_then(serde_json::Value::as_u64)
                        .map(|chars| u32::try_from(chars).unwrap_or(u32::MAX));
                    let snapshot = crate::ipc::browser_cli::browser_text_snapshot(
                        &self.app,
                        &self.manager,
                        ctx.browser_id.clone(),
                        max_chars,
                    )
                    .await
                    .map_err(ipc_to_remote)?;
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::to_value(&snapshot).map_err(|error| {
                            RemoteBrowserError::ExecutionFailed(error.to_string())
                        })?),
                    })
                }
                "snapshot" => {
                    let state = self
                        .manager
                        .get_state(&ctx.browser_id)
                        .map_err(|_| RemoteBrowserError::NotFound(ctx.browser_id.clone()))?;
                    let result = page::eval(
                        &self.app,
                        &self.manager,
                        &ctx.browser_id,
                        AUTOMATION_SNAPSHOT_SCRIPT.to_string(),
                    )
                    .await
                    .map_err(|e| ipc_to_remote(e.into()))?;
                    remote_snapshot_result(
                        &self.manager,
                        &ctx.browser_id,
                        state.generation,
                        &result,
                    )
                }
                "getState" => {
                    let state = self
                        .manager
                        .get_state(&ctx.browser_id)
                        .map_err(|_| RemoteBrowserError::NotFound(ctx.browser_id.clone()))?;
                    let (_, _, vp_rev) = self
                        .manager
                        .get_geometry(&ctx.browser_id)
                        .unwrap_or((None, 1.0, 1));
                    Ok(BrowserCommandResult {
                        success: true,
                        value: Some(serde_json::json!({
                            "browserId": state.browser_id,
                            "url": state.url,
                            "title": state.title,
                            "generation": state.generation.to_string(),
                            "viewportRevision": vp_rev.to_string(),
                            "loading": state.loading,
                            "visible": state.visible,
                        })),
                    })
                }
                _ => Err(RemoteBrowserError::InvalidRequest(format!(
                    "Unsupported command: '{}'",
                    ctx.command
                ))),
            }
        })
    }
}

/// The script a remote `click` runs in the page: a recorded reference (`snapshotId` and
/// `mapRevision`), a selector, or a point (`x`/`y`, or `u`/`v` mapped through `captureRect`).
/// A point fenced on a viewport revision that has since changed is a stale frame.
pub(crate) fn remote_click_script(
    manager: &BrowserManager,
    browser_id: &str,
    p: &serde_json::Value,
) -> Result<String, crate::remote::browser_backend::RemoteBrowserError> {
    use crate::remote::browser_backend::RemoteBrowserError;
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
pub(crate) fn remote_snapshot_result(
    manager: &BrowserManager,
    browser_id: &str,
    generation: u64,
    result: &str,
) -> Result<
    crate::remote::browser_backend::BrowserCommandResult,
    crate::remote::browser_backend::RemoteBrowserError,
> {
    use crate::remote::browser_backend::{BrowserCommandResult, RemoteBrowserError};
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
fn ipc_to_remote(e: IpcError) -> crate::remote::browser_backend::RemoteBrowserError {
    use crate::remote::browser_backend::RemoteBrowserError;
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
pub(crate) fn expected_viewport_revision(
    p: &serde_json::Value,
) -> Result<Option<u64>, crate::remote::browser_backend::RemoteBrowserError> {
    use crate::remote::browser_backend::RemoteBrowserError;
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
pub(crate) fn fill_decode_error_to_remote(
    e: crate::browser::remote_input::ActionDecodeError,
) -> crate::remote::browser_backend::RemoteBrowserError {
    point_click_decode_error_to_remote(e)
}

/// Maps a decoded click failure onto the remote error surface by variant only.
pub(crate) fn point_click_decode_error_to_remote(
    e: crate::browser::remote_input::ActionDecodeError,
) -> crate::remote::browser_backend::RemoteBrowserError {
    use crate::browser::remote_input::ActionDecodeError;
    use crate::remote::browser_backend::RemoteBrowserError;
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
) -> Result<String, crate::remote::browser_backend::RemoteBrowserError> {
    use crate::remote::browser_backend::RemoteBrowserError;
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

#[cfg(test)]
mod r6_fill_tests {
    use super::*;

    /// Builds a mock webview under a session's label so navigation has a target.
    fn open_mock_webview(
        app: &tauri::App<tauri::test::MockRuntime>,
        label: &str,
    ) -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        tauri::WebviewWindowBuilder::new(app, label, Default::default())
            .build()
            .expect("mock webview")
    }

    #[test]
    fn test_r6_10_fill_active_and_css_skip_snapshot_work() {
        // Mobile IME default: reference is "active", no snapshot_id
        let active_params = serde_json::json!({
            "reference": "active",
            "value": "hello",
        });
        let script = build_fill_script(None, "b1", &active_params)
            .expect("active fill must not require snapshotId");
        assert!(
            script.contains("document.activeElement"),
            "Must target activeElement"
        );
        assert!(
            !script.contains("querySelector"),
            "Active fill must not querySelector"
        );
    }

    #[test]
    fn fill_with_ref_but_no_snapshot_is_rejected_not_retargeted() {
        use crate::remote::browser_backend::RemoteBrowserError;
        for params in [
            serde_json::json!({ "ref": "e3", "value": "secret" }),
            serde_json::json!({ "reference": "e3", "value": "secret" }),
        ] {
            let res = build_fill_script(None, "b1", &params);
            assert!(
                matches!(res, Err(RemoteBrowserError::InvalidRequest(_))),
                "a ref without snapshotId must be InvalidRequest: {params}"
            );
        }
    }

    #[test]
    fn test_r6_11_fill_mutation_boundary_revision_check() {
        let params = serde_json::json!({
            "selector": "#input",
            "value": "world",
            "revision": 5,
        });
        let script = build_fill_script(None, "b1", &params).unwrap();
        assert!(
            script.contains("const trackedRevision = el.__ferryx_tracked_revision"),
            "Must capture tracked revision at script start"
        );
        assert!(
            script.contains("el.__ferryx_tracked_revision !== trackedRevision"),
            "Must compare tracked revision before mutation"
        );
        assert!(script.contains("fill superseded"), "Must abort on mismatch");
    }

    /// Fill and click decode through one variant-based mapping: a typed refusal is
    /// `InputRefused` on every path, never a generic execution failure.
    #[test]
    fn fill_decode_error_maps_by_variant_not_text() {
        use crate::browser::remote_input::{ActionDecodeError, RefusedInputToken};
        use crate::remote::browser_backend::RemoteBrowserError;
        assert!(matches!(
            fill_decode_error_to_remote(ActionDecodeError::Failed("element not found".into())),
            RemoteBrowserError::ExecutionFailed(_)
        ));
        assert!(matches!(
            fill_decode_error_to_remote(ActionDecodeError::Failed(
                "no active element to fill".into()
            )),
            RemoteBrowserError::ExecutionFailed(_)
        ));
        assert!(matches!(
            fill_decode_error_to_remote(ActionDecodeError::NotFound("element not found".into())),
            RemoteBrowserError::TargetNotFound(_)
        ));
        assert!(matches!(
            fill_decode_error_to_remote(ActionDecodeError::Malformed("bad".into())),
            RemoteBrowserError::ExecutionFailed(_)
        ));
        let refused = ActionDecodeError::Refused(RefusedInputToken::Iframe.to_input_error());
        assert!(matches!(
            fill_decode_error_to_remote(refused),
            RemoteBrowserError::InputRefused(_)
        ));
    }

    #[test]
    fn fill_scripts_report_missing_target_with_structured_code() {
        for params in [
            serde_json::json!({ "reference": "active", "value": "v" }),
            serde_json::json!({ "selector": "#input", "value": "v" }),
        ] {
            let script = build_fill_script(None, "b1", &params).unwrap();
            assert!(
                script.contains(r#"code: "not_found""#),
                "fill script must tag a missing target with code not_found: {params}"
            );
        }
    }

    #[test]
    fn selector_click_missing_target_maps_to_target_not_found() {
        use crate::browser::remote_input::{
            build_selector_click_script, decode_point_click_result,
        };
        use crate::remote::browser_backend::RemoteBrowserError;
        let script = build_selector_click_script(r##""#btn""##);
        assert!(
            script.contains(r#"ok: false, code: "not_found""#),
            "selector-click script must tag a missing target with code not_found: {script}"
        );
        let missing = decode_point_click_result(
            r#"{"ok":false,"code":"not_found","error":"element not found"}"#,
        )
        .unwrap_err();
        assert!(matches!(
            point_click_decode_error_to_remote(missing),
            RemoteBrowserError::TargetNotFound(_)
        ));
        let untagged =
            decode_point_click_result(r#"{"ok":false,"error":"element not found"}"#).unwrap_err();
        assert!(matches!(
            point_click_decode_error_to_remote(untagged),
            RemoteBrowserError::ExecutionFailed(_)
        ));
    }

    #[tokio::test]
    async fn linked_popup_navigation_refuses_file_urls() {
        let _guard = crate::browser::popup::registry_test_lock().lock().await;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let popup = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-popup-nav-target".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        assert!(crate::browser::popup::link(
            &popup.browser_id,
            "b-popup-nav-opener",
            "h1"
        ));
        let _webview = open_mock_webview(&app, &popup.webview_label);
        let refused = navigate_linked_popup(
            app.handle(),
            &manager,
            "b-popup-nav-opener",
            "h1",
            "file:///tmp/x.html",
        )
        .await;
        assert!(
            refused.is_err(),
            "a page must not load file:// into its popup"
        );
        assert_eq!(
            manager.get_state(&popup.browser_id).unwrap().url,
            "https://example.com/"
        );
        navigate_linked_popup(
            app.handle(),
            &manager,
            "b-popup-nav-opener",
            "h1",
            "https://example.org/cb",
        )
        .await
        .expect("http(s) popup navigation is allowed");
        assert_eq!(
            manager.get_state(&popup.browser_id).unwrap().url,
            "https://example.org/cb"
        );
        crate::browser::popup::unlink(&popup.browser_id);
    }

    #[tokio::test]
    async fn remote_executor_navigate_rejects_local_file_url() {
        use crate::remote::browser_backend::{
            BrowserCommandContext, BrowserCommandExecutor, RemoteBrowserError,
        };
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-remote-nav".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let _webview = open_mock_webview(&app, &state.webview_label);
        let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager));
        let res = executor
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "navigate".into(),
                params: Some(serde_json::json!({ "url": "file:///tmp/x.html" })),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(RemoteBrowserError::SchemeDenied(ref m)) if m.contains("file:///tmp/x.html")),
            "remote navigate to a local file must be denied by the remote URL policy, got {res:?}"
        );
        assert_eq!(manager.get_state(&state.browser_id).unwrap().url, state.url);
        // A malformed URL is a bad request, not a policy denial.
        let malformed = executor
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "navigate".into(),
                params: Some(serde_json::json!({ "url": "https://user:pw@example.com/" })),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(malformed, Err(RemoteBrowserError::InvalidRequest(_))),
            "remote navigate to a malformed URL must be InvalidRequest, got {malformed:?}"
        );
        // Local callers keep the local policy.
        navigate_browser_session(
            app.handle(),
            &manager,
            &state.browser_id,
            "file:///tmp/x.html",
        )
        .await
        .expect("local navigate keeps the local file policy");
    }

    #[tokio::test]
    async fn navigate_without_webview_fails_and_leaves_state_untouched() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-nav-no-webview".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let before = manager.get_state(&state.browser_id).unwrap();
        let err = navigate_browser_session(
            app.handle(),
            &manager,
            &state.browser_id,
            "https://example.org/",
        )
        .await
        .expect_err("navigation without a webview must fail");
        assert_eq!(err.code, IpcErrorCode::WebviewNotFound);
        let after = manager.get_state(&state.browser_id).unwrap();
        assert_eq!(after.url, before.url);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.loading, before.loading);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_reports_a_closed_tab_instead_of_timing_out() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-wait-closed".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let _webview = open_mock_webview(&app, &state.webview_label);
        let handle = app.handle().clone();
        let mut wait = Box::pin(wait_browser_session_with_timeout(
            &handle,
            &manager,
            &state.browser_id,
            crate::browser::model::BrowserWaitCondition::Selector {
                selector: "#never".into(),
            },
            Some(std::time::Duration::from_secs(60)),
        ));
        // The mock runtime drops every eval callback, so each poll's eval fails at once; with
        // the tab still open the wait retries and parks on its poll interval.
        assert!(futures_util::poll!(wait.as_mut()).is_pending());
        app.get_webview(&state.webview_label)
            .expect("webview is open")
            .close()
            .expect("close webview");
        let err = tokio::time::timeout(std::time::Duration::from_secs(600), wait)
            .await
            .expect("the wait must settle")
            .expect_err("a closed tab must fail the wait");
        assert_eq!(err.code, IpcErrorCode::WebviewNotFound);
    }

    #[tokio::test]
    async fn create_without_main_window_fails_and_registers_nothing() {
        use tauri::Manager;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        assert!(
            app.get_window("main").is_none(),
            "the mock app has no main window"
        );
        let manager = Arc::new(BrowserManager::new());
        let err = create_browser_session(
            app.handle(),
            &manager,
            crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-no-main".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            },
        )
        .await
        .expect_err("creation without a main window must fail");
        assert_eq!(err.code, IpcErrorCode::BrowserCreateFailed);
        assert!(manager.get_state("b-no-main").is_err());
        assert!(!CREATED_SESSION_IDS
            .lock()
            .iter()
            .any(|id| id == "b-no-main"));
    }

    #[tokio::test]
    async fn state_load_refuses_storage_from_another_origin() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-state-origin".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://b.example/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let _webview = open_mock_webview(&app, &state.webview_label);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.json");
        std::fs::write(
            &path,
            r#"{"version":2,"browserId":"b-saved","url":"https://a.example/","localStorage":{"token":"secret"}}"#,
        )
        .expect("write state");
        let err = load_browser_state_session(
            app.handle(),
            &manager,
            &state.browser_id,
            path.to_str().unwrap(),
        )
        .await
        .expect_err("another origin's storage must not be restored here");
        assert_eq!(err.code, IpcErrorCode::InvalidArgument);
    }

    #[test]
    fn history_navigation_without_webview_reports_webview_not_found_and_keeps_state() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-history-no-webview".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        manager
            .update_url_with_context(
                &state.browser_id,
                "https://example.org/",
                crate::browser::security::BrowserSecurityContext::Local,
            )
            .unwrap();
        manager
            .update_navigation_state(&state.browser_id, None, None, Some(false), None, None, None)
            .unwrap();
        let before = manager.get_state(&state.browser_id).unwrap();
        let err = history_navigation(app.handle(), &manager, &state.browser_id, false)
            .expect_err("history navigation without a webview must fail");
        assert_eq!(err.code, IpcErrorCode::WebviewNotFound);
        let after = manager.get_state(&state.browser_id).unwrap();
        assert_eq!(after.url, before.url);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.loading, before.loading);
    }

    #[tokio::test]
    async fn remote_reload_without_webview_is_not_found_and_not_left_loading() {
        use crate::remote::browser_backend::{
            BrowserCommandContext, BrowserCommandExecutor, RemoteBrowserError,
        };
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-remote-reload".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        manager
            .update_navigation_state(&state.browser_id, None, None, Some(false), None, None, None)
            .unwrap();
        let before = manager.get_state(&state.browser_id).unwrap();
        let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager));
        let res = executor
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "reload".into(),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(RemoteBrowserError::NotFound(_))),
            "a missing webview must map to NotFound, got {res:?}"
        );
        let after = manager.get_state(&state.browser_id).unwrap();
        assert_eq!(after.generation, before.generation);
        assert!(!after.loading);
    }

    #[tokio::test]
    async fn show_selects_the_tab_and_leaves_revealing_it_to_the_gui() {
        use crate::remote::browser_backend::{BrowserCommandContext, BrowserCommandExecutor};
        use tauri::Listener;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-remote-show".into()),
                workspace_id: None,
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(false),
            })
            .unwrap();
        let _webview = open_mock_webview(&app, &state.webview_label);
        let (switched_tx, switched_rx) = std::sync::mpsc::channel();
        app.listen("browser_tab_switch", move |event| {
            let _ = switched_tx.send(event.payload().to_string());
        });
        GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager))
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "show".into(),
                ..Default::default()
            })
            .await
            .expect("show the tab");
        let payload: serde_json::Value =
            serde_json::from_str(&switched_rx.try_recv().expect("a tab switch request")).unwrap();
        assert_eq!(payload["browserId"], "b-remote-show");
        assert!(!manager.is_visible("b-remote-show").unwrap());
    }

    /// r3 D: a generation mismatch is a stale generation, never Forbidden, so a client keeps its
    /// lease after a navigation; the command does not run.
    #[tokio::test]
    async fn a_generation_mismatch_is_a_stale_generation_not_forbidden() {
        use crate::remote::browser_backend::{
            BrowserCommandContext, BrowserCommandExecutor, RemoteBrowserError,
        };
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-remote-stale-gen".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager));
        let res = executor
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "navigate".into(),
                params: Some(serde_json::json!({ "url": "https://example.org/" })),
                document_generation: Some((state.generation + 1).to_string()),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(RemoteBrowserError::StaleGeneration(_))),
            "a generation mismatch must be StaleGeneration, got {res:?}"
        );
        assert_eq!(manager.get_state(&state.browser_id).unwrap().url, state.url);
    }

    #[test]
    fn ipc_errors_map_to_remote_errors_by_code() {
        use crate::remote::browser_backend::RemoteBrowserError;
        let map = |code| ipc_to_remote(IpcError::new(code, "m"));
        assert!(matches!(
            map(IpcErrorCode::BrowserNotFound),
            RemoteBrowserError::NotFound(_)
        ));
        assert!(matches!(
            map(IpcErrorCode::WebviewNotFound),
            RemoteBrowserError::NotFound(_)
        ));
        // Neither is a lease revocation, so neither may be Forbidden (BROWSER_FORBIDDEN drops it).
        assert!(matches!(
            map(IpcErrorCode::BrowserUrlSchemeDenied),
            RemoteBrowserError::SchemeDenied(_)
        ));
        assert!(matches!(
            map(IpcErrorCode::BrowserStaleRef),
            RemoteBrowserError::StaleRef(_)
        ));
        assert!(matches!(
            map(IpcErrorCode::BrowserAutomationSnapshotStale),
            RemoteBrowserError::StaleRef(_)
        ));
        assert!(matches!(
            map(IpcErrorCode::BrowserUrlInvalid),
            RemoteBrowserError::InvalidRequest(_)
        ));
        assert!(matches!(
            map(IpcErrorCode::BrowserInvalidReference),
            RemoteBrowserError::TargetNotFound(_)
        ));
        assert!(matches!(
            map(IpcErrorCode::BrowserWaitTimeout),
            RemoteBrowserError::WaitTimeout
        ));
        assert!(matches!(
            map(IpcErrorCode::BrowserAutomationFailed),
            RemoteBrowserError::ExecutionFailed(_)
        ));
        let blocked = IpcError::from(crate::browser::BrowserError::DialogBlocking {
            kind: "confirm".into(),
            message: "Leave?".into(),
        });
        assert_eq!(
            ipc_to_remote(blocked),
            RemoteBrowserError::DialogBlocking {
                kind: "confirm".into(),
                message: "Leave?".into()
            }
        );
    }

    #[tokio::test]
    async fn file_cookie_import_reports_profile_and_tab_failures_like_installed_import() {
        use tauri::Manager;
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(Arc::new(BrowserManager::new()));
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("cookies.txt");
        std::fs::write(&file, ".example.com\tTRUE\t/\tFALSE\t0\tsid\tabc\n")
            .expect("write cookie file");
        let import = |profile_id: &str| ImportBrowserCookiesRequest {
            profile_id: profile_id.into(),
            file_path: file.to_string_lossy().into_owned(),
        };
        let reason = |e: &IpcError| {
            e.details
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(|r| r.as_str())
                .map(str::to_owned)
        };

        let bad = cmd_browser_import_cookies(
            app.handle().clone(),
            app.state::<Arc<BrowserManager>>(),
            import("not a valid profile!"),
        )
        .await
        .expect_err("an unknown profile must fail");
        assert_eq!(bad.code, IpcErrorCode::BrowserCookieImportFailed);
        assert_eq!(reason(&bad).as_deref(), Some("no-profile"));

        let no_tab = cmd_browser_import_cookies(
            app.handle().clone(),
            app.state::<Arc<BrowserManager>>(),
            import("default"),
        )
        .await
        .expect_err("a profile with no open tab must fail");
        assert_eq!(no_tab.code, IpcErrorCode::BrowserCookieImportFailed);
        assert_eq!(reason(&no_tab).as_deref(), Some("no-tab"));
    }

    #[tokio::test]
    async fn remote_executor_keypress_rejects_control_character_key() {
        use crate::remote::browser_backend::{
            BrowserCommandContext, BrowserCommandExecutor, RemoteBrowserError,
        };
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-remote-key".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager));
        let res = executor
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "keypress".into(),
                params: Some(serde_json::json!({ "key": "\u{1b}" })),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(RemoteBrowserError::InvalidRequest(_))),
            "remote keypress with a control character must be InvalidRequest, got {res:?}"
        );
    }

    #[tokio::test]
    async fn remote_executor_refuses_unparseable_document_generation_fence() {
        use crate::remote::browser_backend::{
            BrowserCommandContext, BrowserCommandExecutor, RemoteBrowserError,
        };
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let state = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("b-remote-fence".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), Arc::clone(&manager));
        let res = executor
            .execute(BrowserCommandContext {
                browser_id: state.browser_id.clone(),
                command: "getState".into(),
                document_generation: Some("abc".into()),
                ..Default::default()
            })
            .await;
        assert!(
            matches!(res, Err(RemoteBrowserError::InvalidRequest(_))),
            "an unparseable documentGeneration must refuse, got {res:?}"
        );
    }

    #[test]
    fn viewport_revision_fence_refuses_unparseable_values() {
        use crate::remote::browser_backend::RemoteBrowserError;
        assert_eq!(
            expected_viewport_revision(&serde_json::json!({})).unwrap(),
            None
        );
        assert_eq!(
            expected_viewport_revision(&serde_json::json!({ "viewportRevision": "7" })).unwrap(),
            Some(7)
        );
        assert_eq!(
            expected_viewport_revision(&serde_json::json!({ "viewport_revision": 9 })).unwrap(),
            Some(9)
        );
        for bad in [
            serde_json::json!("abc"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            assert!(matches!(
                expected_viewport_revision(&serde_json::json!({ "viewportRevision": bad })),
                Err(RemoteBrowserError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn failed_named_profile_step_discards_registered_session() {
        let manager = BrowserManager::new();
        let request = |id: &str| crate::browser::model::CreateBrowserRequest {
            browser_id: Some(id.into()),
            workspace_id: Some("ws1".into()),
            worktree_path: None,
            url: "https://example.com".into(),
            profile: None,
            zoom_factor: None,
            bounds: None,
            visible: Some(true),
        };
        let tracked = |id: &str| CREATED_SESSION_IDS.lock().iter().any(|t| t == id);

        let failed = manager
            .register_session(request("b-profile-dir-fail"))
            .unwrap();
        record_session_created(&failed.browser_id);
        let res: Result<(), BrowserError> = discard_session_on_error(
            &manager,
            &failed.browser_id,
            Err(BrowserError::CreateFailed("profile dir unavailable".into())),
        );
        assert!(res.is_err());
        assert!(manager.get_state(&failed.browser_id).is_err());
        assert!(!tracked(&failed.browser_id));

        let kept = manager
            .register_session(request("b-profile-dir-ok"))
            .unwrap();
        record_session_created(&kept.browser_id);
        let ok: Result<u8, BrowserError> =
            discard_session_on_error(&manager, &kept.browser_id, Ok(1));
        assert_eq!(ok, Ok(1));
        assert!(manager.get_state(&kept.browser_id).is_ok());
        assert!(tracked(&kept.browser_id));
        discard_failed_session(&manager, &kept.browser_id);
    }

    #[tokio::test]
    async fn test_r6_5_cmd_browser_remote_reclaim_rejects_missing_transport_in_daemon_mode() {
        use tauri::Manager;
        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::new());
        let mgr = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            daemon_client,
        ));
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(mgr);

        // In daemon mode without transport or PureGuiMode flag, reclaim MUST be rejected!
        let res = cmd_browser_remote_reclaim(app.handle().clone()).await;
        assert_eq!(
            res.expect_err("Must reject missing DaemonReclaimTransport in daemon mode")
                .code,
            IpcErrorCode::BrowserHostUnavailable
        );
    }

    #[tokio::test]
    async fn test_r6_5_pure_gui_mode_allows_local_fallback() {
        use tauri::Manager;
        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::new());
        let mgr = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            daemon_client,
        ));
        let broker = Arc::new(crate::browser::remote_driver::RemoteDriverBroker::new());
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(mgr);
        app.manage(broker);
        app.manage(PureGuiMode(true));

        let res = cmd_browser_remote_reclaim(app.handle().clone()).await;
        assert!(
            res.is_ok(),
            "PureGuiMode(true) must allow local broker fallback"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn production_reclaim_transport_fails_when_daemon_is_unreachable() {
        let directory = tempfile::tempdir().expect("tempdir");
        // No daemon listens here, and an existing-only client never spawns one.
        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::existing_only_at(
            directory.path().join("daemon.sock"),
            std::time::Duration::ZERO,
        ));
        let remote_manager = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            Arc::clone(&daemon_client),
        ));
        let transport = ProductionDaemonReclaimTransport::new(remote_manager, daemon_client);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transport.reclaim_daemon_broker(),
        )
        .await
        .expect("reclaim against an absent daemon must settle");
        assert!(
            res.is_err(),
            "reclaim must not report success when the daemon could not revoke control, got {res:?}"
        );
    }

    #[tokio::test]
    async fn test_r6_5_daemon_reclaim_transport_routes_authoritatively() {
        use tauri::Manager;
        struct MockTransport(std::sync::atomic::AtomicU64);
        impl DaemonReclaimTransport for MockTransport {
            fn reclaim_daemon_broker<'a>(
                &'a self,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<u64, IpcError>> + Send + 'a>,
            > {
                Box::pin(
                    async move { Ok(self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst)) },
                )
            }
        }

        let daemon_client = Arc::new(crate::daemon::client::DaemonClient::new());
        let mgr = Arc::new(crate::ipc::remote::RemoteGatewayManager::from_daemon(
            daemon_client,
        ));
        let transport: Arc<dyn DaemonReclaimTransport> =
            Arc::new(MockTransport(std::sync::atomic::AtomicU64::new(77)));
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(mgr);
        app.manage(transport);

        let res = cmd_browser_remote_reclaim(app.handle().clone()).await;
        assert_eq!(
            res.unwrap(),
            77,
            "Must return epoch from registered DaemonReclaimTransport"
        );
    }
}

#[cfg(test)]
mod popup_handle_tests {
    use super::*;

    #[tokio::test]
    async fn test_popup_handle_close_targets_linked_popup_not_opener() {
        use tauri::Listener;

        let _guard = crate::browser::popup::registry_test_lock().lock().await;
        crate::browser::popup::clear_all();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());

        let opener_id = "browser-opener-1";
        let popup_id = "browser-popup-1";
        let handle_id = "p1";

        // Register listener BEFORE calling close_linked_popup to capture the emitted close event
        let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<
            crate::browser::model::BrowserCloseRequestedPayload,
        >();
        app.listen(
            crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
            move |event: tauri::Event| {
                let payload = serde_json::from_str::<
                    crate::browser::model::BrowserCloseRequestedPayload,
                >(event.payload())
                .expect("close event payload must deserialize to BrowserCloseRequestedPayload");
                event_tx
                    .send(payload)
                    .expect("close event receiver must remain active to receive emission");
            },
        );

        // Link popup-1 to opener-1 under handle p1.
        crate::browser::popup::link(popup_id, opener_id, handle_id);
        assert_eq!(
            crate::browser::popup::popup_for_handle(opener_id, handle_id).as_deref(),
            Some(popup_id)
        );

        // When close_linked_popup is called with (opener_id, handle_id),
        // it must emit BROWSER_CLOSE_REQUESTED_EVENT targeting popup_id, NEVER opener_id!
        close_linked_popup(app.handle(), &manager, opener_id, handle_id).await;

        // Await event with a bounded timeout to eliminate timing luck from asynchronous dispatch
        let emitted = tokio::time::timeout(std::time::Duration::from_secs(5), event_rx.recv())
            .await
            .expect("close event emission timed out")
            .expect("close event channel closed without event");

        assert_eq!(
            emitted.browser_id, popup_id,
            "emitted close request must target the child popup ({popup_id}), not opener ({opener_id})"
        );
        assert_ne!(
            emitted.browser_id, opener_id,
            "opener must never be targeted by popup handle close"
        );

        // The popup is now unlinked, and was targeted:
        assert_eq!(
            crate::browser::popup::popup_for_handle(opener_id, handle_id),
            None
        );

        crate::browser::popup::clear_all();
    }

    #[tokio::test]
    async fn test_popup_handle_close_race_records_pending_close_and_discards_late_creation() {
        let _guard = crate::browser::popup::registry_test_lock().lock().await;
        crate::browser::popup::clear_all();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());

        let opener_id = "browser-opener-race";
        let handle_id = "p_race_1";

        // Close request arrives BEFORE the popup finishes creation:
        close_linked_popup(app.handle(), &manager, opener_id, handle_id).await;

        // Pending close is recorded:
        assert!(crate::browser::popup::is_pending_close(
            opener_id, handle_id
        ));

        // When late creation attempts to link, it is rejected:
        let linked = crate::browser::popup::link("browser-popup-late", opener_id, handle_id);
        assert!(
            !linked,
            "late creation must be rejected when pending close exists"
        );

        // The link registry does NOT register the late popup:
        assert_eq!(
            crate::browser::popup::popup_for_handle(opener_id, handle_id),
            None
        );
        assert_eq!(crate::browser::popup::lookup("browser-popup-late"), None);

        crate::browser::popup::clear_all();
    }

    #[tokio::test]
    async fn closing_an_opener_drops_its_pending_closes_and_popup_links() {
        let _guard = crate::browser::popup::registry_test_lock().lock().await;
        crate::browser::popup::clear_all();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let opener = manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some("browser-opener-closing".into()),
                workspace_id: Some("ws1".into()),
                worktree_path: None,
                url: "https://example.com".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .unwrap();
        crate::browser::popup::record_pending_close(&opener.browser_id, "never-created");
        assert!(crate::browser::popup::link(
            "browser-popup-orphan",
            &opener.browser_id,
            "p1"
        ));

        close_browser_session(app.handle(), &manager, &opener.browser_id, None)
            .await
            .expect("close the opener");

        assert!(!crate::browser::popup::is_pending_close(
            &opener.browser_id,
            "never-created"
        ));
        assert_eq!(crate::browser::popup::lookup("browser-popup-orphan"), None);
        crate::browser::popup::clear_all();
    }
}

#[cfg(test)]
mod desktop_reclaim_tests {
    use super::*;
    use crate::browser::agent::service::{lease_tab_for_test, tab_lease_epoch_for_test};

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(Arc::new(BrowserManager::new()));
        app
    }

    /// Leases `browser_id` to an agent, so a later refusal proves the desktop reclaimed it.
    fn leased(browser_id: &str) -> String {
        assert!(
            lease_tab_for_test(browser_id)
                .expect("agent takes the lease")
                .is_some(),
            "the agent holds the tab before the desktop command"
        );
        browser_id.to_string()
    }

    fn assert_reclaimed(browser_id: &str) {
        assert_eq!(
            tab_lease_epoch_for_test(browser_id),
            None,
            "{browser_id}: the desktop command must end the agent lease"
        );
        assert!(
            lease_tab_for_test(browser_id).is_err(),
            "{browser_id}: the reclaimed tab stays off-limits to agents until resumed"
        );
    }

    #[tokio::test]
    async fn desktop_history_and_reload_commands_reclaim_an_agent_leased_tab() {
        let app = mock_app();
        let handle = app.handle();

        let back = leased("desktop-reclaim-back");
        let _ = cmd_browser_go_back(handle.clone(), app.state(), back.clone()).await;
        assert_reclaimed(&back);

        let forward = leased("desktop-reclaim-forward");
        let _ = cmd_browser_go_forward(handle.clone(), app.state(), forward.clone()).await;
        assert_reclaimed(&forward);

        let reload = leased("desktop-reclaim-reload");
        let _ = cmd_browser_reload(handle.clone(), app.state(), reload.clone(), None).await;
        assert_reclaimed(&reload);
    }

    #[tokio::test]
    async fn desktop_page_commands_reclaim_an_agent_leased_tab() {
        let app = mock_app();
        let handle = app.handle();

        let highlight = leased("desktop-reclaim-highlight");
        let selector = String::from("#x");
        let _ =
            cmd_browser_highlight(handle.clone(), app.state(), highlight.clone(), selector).await;
        assert_reclaimed(&highlight);

        let dialog = leased("desktop-reclaim-dialog");
        let request = BrowserDialogHandleRequest {
            browser_id: dialog.clone(),
            action: "accept".into(),
            prompt_text: None,
        };
        let _ = cmd_browser_handle_dialog(handle.clone(), app.state(), request).await;
        assert_reclaimed(&dialog);

        let policy = leased("desktop-reclaim-dialog-policy");
        let request = BrowserDialogPolicyRequest {
            browser_id: policy.clone(),
            policy: "accept".into(),
        };
        let _ = cmd_browser_set_dialog_policy(handle.clone(), app.state(), request).await;
        assert_reclaimed(&policy);

        let act = leased("desktop-reclaim-act");
        let request = BrowserAutomationRequest {
            browser_id: act.clone(),
            generation: 0,
            action: BrowserAutomationAction::Click {
                reference: "e1".into(),
            },
            postcondition: None,
        };
        let _ = cmd_browser_automation_act(handle.clone(), app.state(), request).await;
        assert_reclaimed(&act);
    }
}

#[cfg(all(
    test,
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod engine_reload_tests {
    use super::*;

    #[tokio::test]
    async fn a_stuck_engine_open_is_the_typed_timeout_and_abandons_the_tab() {
        // Task 24: an engine create that never got through held its caller for minutes and
        // every create queued behind it. A zero limit stands in for the wait running out.
        let abandoned = std::cell::Cell::new(false);
        let error = open_within(std::future::pending(), std::time::Duration::ZERO, || {
            abandoned.set(true)
        })
        .await
        .expect_err("an open that never ends times out");
        assert_eq!(error.code, IpcErrorCode::Timeout);
        assert_eq!(
            error.details,
            Some(serde_json::json!({ "reason": "engine_open_timeout" }))
        );
        assert!(abandoned.get(), "the late open must find no entry to open");

        // An open that is through is never abandoned, whatever the limit.
        let abandoned = std::cell::Cell::new(false);
        open_within(
            std::future::ready(Ok(())),
            std::time::Duration::ZERO,
            || abandoned.set(true),
        )
        .await
        .expect("a finished open is kept");
        assert!(!abandoned.get());
    }

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        app.manage(Arc::new(BrowserManager::new()));
        app
    }

    fn engine_session(app: &tauri::App<tauri::test::MockRuntime>, browser_id: &str) {
        let manager = app.state::<Arc<BrowserManager>>();
        manager
            .register_session(crate::browser::model::CreateBrowserRequest {
                browser_id: Some(browser_id.into()),
                workspace_id: None,
                worktree_path: None,
                url: "https://example.com/".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: None,
            })
            .expect("register");
        manager
            .set_engine(browser_id, crate::browser::BrowserEngine::Chromium)
            .expect("engine");
    }

    /// T2: every new tab, in a pane or in Browser mode, asks for Chromium; a popup and a site
    /// pinned to the system engine are the only tabs that ask for the system webview.
    #[test]
    fn only_popups_and_system_pinned_sites_ask_for_the_system_webview() {
        use crate::browser::BrowserEngine::{Chromium, System};
        assert_eq!(requested_engine(false, None, true), Ok(Chromium));
        assert_eq!(requested_engine(false, Some(Chromium), true), Ok(Chromium));
        assert_eq!(
            requested_engine(true, None, true),
            Ok(System),
            "a popup moved to Chromium"
        );
        assert_eq!(
            requested_engine(false, Some(System), true),
            Ok(System),
            "a pinned site moved to Chromium"
        );
        assert_eq!(requested_engine(true, Some(System), true), Ok(System));
        // Todo 66: a pin in a profile the system engine has no store for is refused, never
        // opened on Chromium against the pin.
        assert_eq!(
            requested_engine(false, Some(System), false),
            Err(SystemEngineLacksProfile)
        );
        assert_eq!(requested_engine(false, None, false), Ok(Chromium));
        assert_eq!(requested_engine(false, Some(Chromium), false), Ok(Chromium));
        assert_eq!(
            system_engine_keeps_profile(Some(&BrowserProfileId::Named("qa".into()))),
            !cfg!(target_os = "macos")
        );
        assert!(system_engine_keeps_profile(Some(
            &BrowserProfileId::Default
        )));
        assert!(system_engine_keeps_profile(Some(
            &BrowserProfileId::Private
        )));
        assert!(system_engine_keeps_profile(None));
    }

    /// Todo 66: a new tab in a named profile on a site pinned to the system engine opens on the
    /// system engine where that engine keeps the profile (Windows, Linux) and is refused with a
    /// typed error where it cannot (macOS), on the same resolver every create uses.
    #[test]
    fn a_pinned_site_in_a_named_profile_opens_on_the_system_engine_or_is_refused() {
        use crate::browser::BrowserEngine::System;
        let app = tauri::test::mock_app();
        crate::browser::codec_fallback::set_tab_engine("pin-named-new", Some(System));
        let request = CreateBrowserRequest {
            browser_id: Some("pin-named-new".into()),
            workspace_id: None,
            worktree_path: None,
            url: "http://127.0.0.1:18777/h264".into(),
            profile: Some(BrowserProfileId::Named("qa".into())),
            zoom_factor: None,
            bounds: None,
            visible: Some(false),
        };
        let resolved = tauri::async_runtime::block_on(create_engine(app.handle(), &request, false));
        crate::browser::codec_fallback::set_tab_engine("pin-named-new", None);
        if cfg!(target_os = "macos") {
            let error = resolved.expect_err("WebKit has no store for a named profile");
            assert_eq!(error.code, IpcErrorCode::BrowserProfileEngineUnavailable);
            let details = error.details.expect("typed details");
            assert_eq!(details["profile"], "qa");
            assert_eq!(details["site"], "127.0.0.1");
            assert_eq!(details["engine"], "system");
        } else {
            assert_eq!(resolved.expect("the pin wins"), System);
        }
    }

    /// Todo 66 on macOS: the create itself (GUI new tab, restore, lease, pipe) is refused before
    /// any session or webview exists.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_create_leaves_no_session_behind() {
        use crate::browser::BrowserEngine::System;
        let app = tauri::test::mock_app();
        let manager = Arc::new(BrowserManager::new());
        crate::browser::codec_fallback::set_tab_engine("pin-named-create", Some(System));
        let request = CreateBrowserRequest {
            browser_id: Some("pin-named-create".into()),
            workspace_id: None,
            worktree_path: None,
            url: "http://127.0.0.1:18777/h264".into(),
            profile: Some(BrowserProfileId::Named("qa".into())),
            zoom_factor: None,
            bounds: None,
            visible: Some(false),
        };
        let created = tauri::async_runtime::block_on(create_browser_session_in_window(
            app.handle(),
            &manager,
            request,
            None,
            None,
        ));
        crate::browser::codec_fallback::set_tab_engine("pin-named-create", None);
        let error = created.expect_err("refused, not opened on Chromium");
        assert_eq!(error.code, IpcErrorCode::BrowserProfileEngineUnavailable);
        assert!(manager.get_state("pin-named-create").is_err());
    }

    /// Todo 54: a suspended tab is listed on the engine its restore would open it on, resolved
    /// from the tab's and its site's engine choice now, not on the engine it last ran on.
    #[test]
    fn a_suspended_tab_is_listed_on_the_engine_its_restore_opens() {
        use crate::browser::BrowserEngine::{Chromium, System};
        use crate::browser::SuspendedBrowser;
        let app = tauri::test::mock_app();
        let manager = BrowserManager::new();
        let suspended = |id: &str, profile: BrowserProfileId| SuspendedBrowser {
            browser_id: id.to_string(),
            url: "https://list-engine.test/watch".into(),
            title: None,
            workspace_id: None,
            worktree_path: None,
            profile: Some(profile),
            zoom_factor: None,
        };
        manager.set_suspended(vec![
            suspended("list-engine-pinned", BrowserProfileId::Default),
            suspended("list-engine-plain", BrowserProfileId::Default),
            suspended("list-engine-named", BrowserProfileId::Named("qa".into())),
        ]);
        crate::browser::codec_fallback::set_tab_engine("list-engine-pinned", Some(System));
        crate::browser::codec_fallback::set_tab_engine("list-engine-named", Some(System));

        let listed = tauri::async_runtime::block_on(list_tabs(app.handle(), &manager));
        let engine_of = |id: &str| {
            listed
                .iter()
                .find(|tab| tab.browser_id == id)
                .map(|tab| (tab.engine, tab.suspended))
        };
        assert_eq!(engine_of("list-engine-pinned"), Some((System, true)));
        assert_eq!(engine_of("list-engine-plain"), Some((Chromium, true)));
        // On macOS its wake is refused (todo 66); the list still names the pinned engine.
        assert_eq!(engine_of("list-engine-named"), Some((System, true)));
        for id in ["list-engine-pinned", "list-engine-named"] {
            crate::browser::codec_fallback::set_tab_engine(id, None);
        }
    }

    /// A Chromium close names the session its window was opened for, so the UI can tell a late
    /// close of an earlier window from one of the session now registered under the id.
    #[test]
    fn an_engine_close_carries_the_closed_windows_session_not_the_live_one() {
        use tauri::Listener;
        let app = mock_app();
        engine_session(&app, "close-seq");
        let manager = Arc::clone(app.state::<Arc<BrowserManager>>().inner());
        let live = manager.session_sequence("close-seq").expect("registered");
        crate::browser::cef_engine::fake::opened_tab("close-seq-profile", "close-seq", live + 7);
        let (sender, closes) = std::sync::mpsc::channel::<String>();
        let sender = std::sync::Mutex::new(sender);
        app.listen_any(
            crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
            move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            },
        );
        let sink = cef_event_sink(app.handle().clone(), Arc::clone(&manager));
        sink(
            "close-seq-profile",
            crate::browser::cef_engine::Event::Closed {
                tab: "close-seq".into(),
                reason: crate::browser::cef_engine::ClosedReason::Page,
            },
        );
        let payload: serde_json::Value = serde_json::from_str(
            &closes
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("close event"),
        )
        .unwrap();
        assert_eq!(payload["sessionSequence"], live + 7);
        crate::browser::cef_engine::fake::remove("close-seq-profile");
    }

    /// R18 1b: a page close of a tab the engine table no longer holds is late (Ferryx closed the
    /// tab, and maybe opened the id again since) and names no session, so it emits nothing; an
    /// engine exit with no entry still reaches the UI.
    #[test]
    fn a_page_close_of_a_forgotten_engine_tab_is_dropped() {
        use tauri::Listener;
        let app = mock_app();
        engine_session(&app, "late-close");
        let manager = Arc::clone(app.state::<Arc<BrowserManager>>().inner());
        assert!(!crate::browser::cef_engine::is_cef_tab("late-close"));
        let (sender, closes) = std::sync::mpsc::channel::<String>();
        let sender = std::sync::Mutex::new(sender);
        app.listen_any(
            crate::browser::guest::BROWSER_CLOSE_REQUESTED_EVENT,
            move |event| {
                let _ = sender.lock().unwrap().send(event.payload().to_string());
            },
        );
        let sink = cef_event_sink(app.handle().clone(), Arc::clone(&manager));
        for reason in [
            crate::browser::cef_engine::ClosedReason::Page,
            crate::browser::cef_engine::ClosedReason::EngineExited,
        ] {
            sink(
                "late-close-profile",
                crate::browser::cef_engine::Event::Closed {
                    tab: "late-close".into(),
                    reason,
                },
            );
        }
        let payload: serde_json::Value = serde_json::from_str(
            &closes
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("close event"),
        )
        .unwrap();
        assert_eq!(
            payload["reason"], "engineExited",
            "the page close emitted nothing"
        );
    }

    /// F_links D5: over the popup cap the engine window is closed even when the engine refuses
    /// the throwaway adopt, so the held window is never left behind.
    #[test]
    fn a_capped_engine_popup_is_closed_even_when_its_adopt_is_refused() {
        let app = mock_app();
        let manager = Arc::clone(app.state::<Arc<BrowserManager>>().inner());
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&lines);
        crate::browser::cef_engine::fake::install(
            "capped-profile",
            &[],
            Arc::new(move |line: &str| {
                seen.lock().push(line.to_string());
                let refuse = line.starts_with("adopt ");
                Some(if refuse {
                    vec![crate::browser::cef_engine::fake::REFUSE.to_string()]
                } else {
                    Vec::new()
                })
            }),
        );
        let now = std::time::Instant::now();
        for _ in 0..crate::browser::manager::POPUP_RATE_CAP {
            assert!(manager.admit_popup_open("capped-opener", now));
        }
        adopt_cef_popup(
            app.handle(),
            &manager,
            "capped-profile",
            7,
            "https://a.test/".into(),
            None,
            Some("capped-opener"),
        );
        crate::browser::cef_engine::fake::remove("capped-profile");
        let tab = "popup-discarded-capped-profile-7";
        assert_eq!(
            *lines.lock(),
            [format!("adopt {tab} 7"), format!("close {tab}")]
        );
        assert!(!crate::browser::cef_engine::is_cef_tab(tab));
    }

    #[test]
    fn only_a_chromium_tab_missing_from_its_engine_is_gone() {
        let app = mock_app();
        engine_session(&app, "gone-check");
        let state = app
            .state::<Arc<BrowserManager>>()
            .get_state("gone-check")
            .unwrap();
        assert!(is_engine_tab_gone(&state, false, false));
        assert!(!is_engine_tab_gone(&state, true, false));
        assert!(!is_engine_tab_gone(&state, false, true));
        let webkit = BrowserState {
            engine: crate::browser::BrowserEngine::default(),
            ..state
        };
        assert!(!is_engine_tab_gone(&webkit, false, false));
    }

    /// R4 defect 1: an open that ends between the two reads (it adds the tab to the engine's
    /// table, then ends the opening state) never makes the tab look gone, which would send the
    /// engine a second open. Each read sees the world after the reads before it.
    #[test]
    fn an_open_ending_between_the_reads_never_looks_gone() {
        use std::cell::Cell;
        let app = mock_app();
        engine_session(&app, "race-check");
        let state = app
            .state::<Arc<BrowserManager>>()
            .get_state("race-check")
            .unwrap();
        // The open finishes right after the first read: before it, the tab is opening and not
        // served; after it, served and no longer opening. Read the other way round, both
        // flags come back false.
        let reads = Cell::new(0);
        let next_read = || {
            let n = reads.get();
            reads.set(n + 1);
            n
        };
        let (opening, is_cef_tab) =
            sample_engine_tab_with(|| next_read() == 0, || next_read() >= 1);
        assert!(
            !is_engine_tab_gone(&state, is_cef_tab, opening),
            "opening={opening} served={is_cef_tab}"
        );
    }

    /// N3: a tab whose open is still running is not gone, so a reload or navigate in that
    /// window does not start a second open (a second `Open` command) for it.
    #[test]
    fn a_tab_being_opened_is_not_gone() {
        let app = mock_app();
        engine_session(&app, "opening-check");
        let state = app
            .state::<Arc<BrowserManager>>()
            .get_state("opening-check")
            .unwrap();
        let opening =
            crate::browser::cef_engine::begin_opening("opening-check").expect("first open");
        let (now_opening, is_cef_tab) = sample_engine_tab("opening-check");
        assert!(!is_engine_tab_gone(&state, is_cef_tab, now_opening));
        drop(opening);
        let (now_opening, is_cef_tab) = sample_engine_tab("opening-check");
        assert!(is_engine_tab_gone(&state, is_cef_tab, now_opening));
    }

    /// D1: reopening a gone tab runs its open once; the load the caller started keeps going,
    /// the tab is served again, and a second reopen while the first runs opens nothing.
    #[tokio::test]
    async fn reopening_a_gone_tab_serves_it_again_and_opens_it_once() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let app = mock_app();
        engine_session(&app, "reopen-ok");
        let manager = Arc::clone(&app.state::<Arc<BrowserManager>>());
        manager.begin_reload("reopen-ok").expect("reload");
        let second_open_ran = AtomicBool::new(false);
        let open = async {
            let state = manager.get_state("reopen-ok")?;
            let (opening, is_cef_tab) = sample_engine_tab("reopen-ok");
            assert!(
                !is_engine_tab_gone(&state, is_cef_tab, opening),
                "not gone while its open runs"
            );
            let second = reopen_engine_tab_with(
                app.handle(),
                &manager,
                "reopen-ok",
                "https://example.com/",
                async {
                    second_open_ran.store(true, Ordering::SeqCst);
                    Ok::<(), IpcError>(())
                },
            );
            second
                .await
                .expect("the running open serves the second load");
            crate::browser::cef_engine::fake::install(
                "reopen-ok-profile",
                &["reopen-ok"],
                Arc::new(|_| Some(Vec::new())),
            );
            Ok::<(), IpcError>(())
        };
        reopen_engine_tab_with(
            app.handle(),
            &manager,
            "reopen-ok",
            "https://example.com/",
            open,
        )
        .await
        .expect("reopened");
        assert!(!second_open_ran.load(Ordering::SeqCst), "one open per tab");
        assert!(crate::browser::cef_engine::is_cef_tab("reopen-ok"));
        assert!(!crate::browser::cef_engine::is_opening("reopen-ok"));
        let state = manager.get_state("reopen-ok").unwrap();
        assert!(!is_engine_tab_gone(&state, true, false));
        assert!(
            state.loading,
            "the reopened tab's engine reports the load's end"
        );
        assert_eq!(state.load_error, None);
        crate::browser::cef_engine::fake::remove("reopen-ok-profile");
    }

    /// R1: a navigation made while the tab's open runs is recorded and accepted, and the engine
    /// is sent it once it holds the tab; one back to the page being opened sends nothing.
    #[tokio::test]
    async fn a_navigation_while_the_tab_opens_reaches_the_engine_after_the_open() {
        use parking_lot::Mutex;
        let app = mock_app();
        engine_session(&app, "opening-nav");
        let manager = Arc::clone(&app.state::<Arc<BrowserManager>>());
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&lines);
        let open = async {
            cmd_browser_navigate(
                app.handle().clone(),
                app.state(),
                "opening-nav".into(),
                "https://example.com/next".into(),
            )
            .await
            .expect("a tab being opened takes the navigation");
            assert_eq!(
                manager.get_state("opening-nav")?.url,
                "https://example.com/next"
            );
            assert!(
                lines.lock().is_empty(),
                "nothing reaches the engine before it holds the tab"
            );
            // R4 defect 3: the engine reports the page the open started with (its address and
            // load end) before the queued navigation runs.
            manager.update_navigation_state(
                "opening-nav",
                Some("https://example.com/".into()),
                None,
                Some(false),
                None,
                None,
                None,
            )?;
            crate::browser::cef_engine::fake::install(
                "opening-nav-profile",
                &["opening-nav"],
                Arc::new(move |line: &str| {
                    seen.lock().push(line.to_string());
                    Some(Vec::new())
                }),
            );
            Ok::<(), IpcError>(())
        };
        reopen_engine_tab_with(
            app.handle(),
            &manager,
            "opening-nav",
            "https://example.com/",
            open,
        )
        .await
        .expect("opened");
        assert_eq!(
            *lines.lock(),
            ["navigate opening-nav https://example.com/next".to_string()]
        );
        assert!(!crate::browser::cef_engine::is_opening("opening-nav"));
        let after_open = manager.get_state("opening-nav").unwrap();
        // The queued navigation's load is its own: an agent waiting for it is not handed the
        // opened page's finished load.
        assert_eq!(after_open.url, "https://example.com/next");
        assert!(
            after_open.loading,
            "the queued navigation's load is still running"
        );
        crate::browser::cef_engine::fake::remove("opening-nav-profile");

        use crate::browser::cef_engine::Event;
        // R5 defect 1: a fast (cached) queued page reports its load start and end while the
        // navigate command is still being sent. Its load must end there, not be restarted
        // afterwards and left to the stall watchdog's timeout.
        engine_session(&app, "opening-fast");
        let sink = cef_event_sink(app.handle().clone(), Arc::clone(&manager));
        let open = async {
            cmd_browser_navigate(
                app.handle().clone(),
                app.state(),
                "opening-fast".into(),
                "https://example.com/fast".into(),
            )
            .await
            .expect("navigate");
            crate::browser::cef_engine::fake::install(
                "opening-fast-profile",
                &["opening-fast"],
                Arc::new(move |line: &str| {
                    if line.starts_with("navigate ") {
                        for loading in [true, false] {
                            let tab = "opening-fast".to_string();
                            let url = Some("https://example.com/fast".to_string());
                            sink(
                                "opening-fast-profile",
                                Event::Loading {
                                    tab,
                                    loading,
                                    can_go_back: true,
                                    can_go_forward: false,
                                    url,
                                },
                            );
                        }
                    }
                    Some(Vec::new())
                }),
            );
            Ok::<(), IpcError>(())
        };
        reopen_engine_tab_with(
            app.handle(),
            &manager,
            "opening-fast",
            "https://example.com/",
            open,
        )
        .await
        .expect("opened");
        let fast = manager.get_state("opening-fast").unwrap();
        assert_eq!(fast.url, "https://example.com/fast");
        // Not loading means the watchdog has nothing to expire, so no Timeout follows.
        assert!(
            !fast.loading,
            "the queued page's own load end ended its load"
        );
        assert_eq!(fast.load_error, None);
        assert_eq!(fast.load_error_code, None);
        crate::browser::cef_engine::fake::remove("opening-fast-profile");

        engine_session(&app, "opening-same");
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&lines);
        let open = async {
            cmd_browser_navigate(
                app.handle().clone(),
                app.state(),
                "opening-same".into(),
                "https://example.com/".into(),
            )
            .await
            .expect("navigate");
            crate::browser::cef_engine::fake::install(
                "opening-same-profile",
                &["opening-same"],
                Arc::new(move |line: &str| {
                    seen.lock().push(line.to_string());
                    Some(Vec::new())
                }),
            );
            Ok::<(), IpcError>(())
        };
        reopen_engine_tab_with(
            app.handle(),
            &manager,
            "opening-same",
            "https://example.com/",
            open,
        )
        .await
        .expect("opened");
        assert!(lines.lock().is_empty(), "the open already loads that page");
        crate::browser::cef_engine::fake::remove("opening-same-profile");
    }

    /// R5 defect 2: the opened page's address and load end arriving after the queued navigation
    /// was sent (engine events carry no generation) neither put its URL back nor end the queued
    /// load; the queued page's own events still do.
    #[tokio::test]
    async fn late_events_of_the_opened_page_do_not_pass_for_the_queued_one() {
        use crate::browser::cef_engine::Event;
        let app = mock_app();
        engine_session(&app, "opening-late");
        let manager = Arc::clone(&app.state::<Arc<BrowserManager>>());
        let open = async {
            cmd_browser_navigate(
                app.handle().clone(),
                app.state(),
                "opening-late".into(),
                "https://example.com/next".into(),
            )
            .await
            .expect("navigate");
            crate::browser::cef_engine::fake::install(
                "opening-late-profile",
                &["opening-late"],
                Arc::new(|_| Some(Vec::new())),
            );
            Ok::<(), IpcError>(())
        };
        reopen_engine_tab_with(
            app.handle(),
            &manager,
            "opening-late",
            "https://example.com/",
            open,
        )
        .await
        .expect("opened");
        let sink = cef_event_sink(app.handle().clone(), Arc::clone(&manager));
        let tab = || "opening-late".to_string();
        let loading = |loading, url: &str| Event::Loading {
            tab: tab(),
            loading,
            can_go_back: true,
            can_go_forward: false,
            url: Some(url.to_string()),
        };
        let queued = manager.get_state("opening-late").unwrap();

        sink(
            "opening-late-profile",
            Event::Address {
                tab: tab(),
                url: "https://example.com/".into(),
            },
        );
        sink(
            "opening-late-profile",
            loading(false, "https://example.com/"),
        );
        let state = manager.get_state("opening-late").unwrap();
        assert_eq!(
            state.url, "https://example.com/next",
            "the opened page's address is stale"
        );
        assert!(
            state.loading,
            "the opened page's load end is not the queued page's"
        );
        assert_eq!(state.generation, queued.generation);

        sink(
            "opening-late-profile",
            loading(true, "https://example.com/next"),
        );
        sink(
            "opening-late-profile",
            Event::Address {
                tab: tab(),
                url: "https://example.com/next".into(),
            },
        );
        sink(
            "opening-late-profile",
            loading(false, "https://example.com/next"),
        );
        let state = manager.get_state("opening-late").unwrap();
        assert_eq!(state.url, "https://example.com/next");
        assert!(
            !state.loading,
            "the queued page's own load end ends its load"
        );
        crate::browser::cef_engine::fake::remove("opening-late-profile");
    }

    /// R6 item 2: when the engine refuses the queued navigation, it still shows the opened page,
    /// so that page's next address is taken instead of dropped.
    #[tokio::test]
    async fn a_refused_queued_navigation_leaves_the_opened_page_events_alone() {
        use crate::browser::cef_engine::Event;
        let app = mock_app();
        engine_session(&app, "opening-refused");
        let manager = Arc::clone(&app.state::<Arc<BrowserManager>>());
        let open = async {
            cmd_browser_navigate(
                app.handle().clone(),
                app.state(),
                "opening-refused".into(),
                "https://example.com/next".into(),
            )
            .await
            .expect("navigate");
            crate::browser::cef_engine::fake::install(
                "opening-refused-profile",
                &["opening-refused"],
                Arc::new(|line: &str| {
                    let refuse = line.starts_with("navigate ");
                    Some(if refuse {
                        vec![crate::browser::cef_engine::fake::REFUSE.to_string()]
                    } else {
                        Vec::new()
                    })
                }),
            );
            Ok::<(), IpcError>(())
        };
        reopen_engine_tab_with(
            app.handle(),
            &manager,
            "opening-refused",
            "https://example.com/",
            open,
        )
        .await
        .expect("opened");
        let refused = manager.get_state("opening-refused").unwrap();
        assert!(!refused.loading, "the refusal ends the queued load");
        assert!(refused.load_error.is_some());

        let sink = cef_event_sink(app.handle().clone(), Arc::clone(&manager));
        sink(
            "opening-refused-profile",
            Event::Address {
                tab: "opening-refused".into(),
                url: "https://example.com/".into(),
            },
        );
        let state = manager.get_state("opening-refused").unwrap();
        assert_eq!(
            state.url, "https://example.com/",
            "the page the engine shows"
        );
        crate::browser::cef_engine::fake::remove("opening-refused-profile");
    }

    /// D1: navigating a tab its engine gave up on goes to the reopen, not to a missing webview;
    /// when the reopen cannot happen the navigation's load ends with the reason.
    #[tokio::test]
    async fn navigating_a_tab_its_engine_gave_up_on_reopens_it_or_ends_the_load() {
        let app = mock_app();
        engine_session(&app, "gone-navigate");
        let result = cmd_browser_navigate(
            app.handle().clone(),
            app.state(),
            "gone-navigate".into(),
            "https://example.com/next".into(),
        )
        .await;
        let error = result.expect_err("no engine to reopen the tab in");
        assert_ne!(error.code, crate::ipc::error::IpcErrorCode::WebviewNotFound);
        let state = app
            .state::<Arc<BrowserManager>>()
            .get_state("gone-navigate")
            .unwrap();
        assert_eq!(state.url, "https://example.com/next");
        assert!(!state.loading, "the reopen failure ends the load");
        assert_eq!(state.load_error.as_deref(), Some(error.message.as_str()));
        assert!(!crate::browser::cef_engine::is_opening("gone-navigate"));
    }

    /// The crash Reload button on a tab the engine gave up on reopens it; when that cannot
    /// happen the load ends with the reason instead of spinning until the stall watchdog.
    #[tokio::test]
    async fn reloading_a_tab_its_engine_gave_up_on_reopens_it_or_ends_the_load() {
        let app = mock_app();
        engine_session(&app, "gone-reload");
        let result = cmd_browser_reload(
            app.handle().clone(),
            app.state(),
            "gone-reload".into(),
            None,
        )
        .await;
        let error = result.expect_err("no engine to reopen the tab in");
        assert_ne!(error.code, crate::ipc::error::IpcErrorCode::WebviewNotFound);
        let state = app
            .state::<Arc<BrowserManager>>()
            .get_state("gone-reload")
            .unwrap();
        assert!(!state.loading, "the reopen failure ends the load");
        assert_eq!(state.load_error.as_deref(), Some(error.message.as_str()));
    }

    /// A CEF tab whose engine is restarting refuses the reload; the load ends with that error.
    #[tokio::test]
    async fn a_refused_engine_reload_ends_the_load() {
        let app = mock_app();
        engine_session(&app, "refused-reload");
        crate::browser::cef_engine::fake::orphan_tab("refused-reload-profile", "refused-reload");
        let result = cmd_browser_reload(
            app.handle().clone(),
            app.state(),
            "refused-reload".into(),
            None,
        )
        .await;
        assert!(result.is_err());
        let state = app
            .state::<Arc<BrowserManager>>()
            .get_state("refused-reload")
            .unwrap();
        assert!(!state.loading);
        assert!(state.load_error.is_some());
        crate::browser::cef_engine::fake::remove("refused-reload-profile");
    }

    /// D9: a Chromium tab answers its own dialogs for a person until an agent drives it. Tab
    /// creation and a remote viewer's read send no dialog capture; the first driver command
    /// arms it, exactly once.
    #[tokio::test]
    async fn dialog_capture_is_armed_by_the_first_agent_command_not_by_tab_creation() {
        use crate::remote::browser_backend::{BrowserCommandContext, BrowserCommandExecutor};
        use ferryx_browser_engine_protocol::{Command as EngineCommand, Event as EngineEvent};
        let app = mock_app();
        engine_session(&app, "armed-by-agent");
        let calls = Arc::new(std::sync::Mutex::new(
            Vec::<(String, serde_json::Value)>::new(),
        ));
        let recorded = Arc::clone(&calls);
        crate::browser::cef_engine::fake::install(
            "armed-by-agent-profile",
            &["armed-by-agent"],
            Arc::new(move |line: &str| {
                let Some(EngineCommand::Devtools {
                    tab,
                    id,
                    method,
                    params,
                }) = EngineCommand::parse(line)
                else {
                    return Some(Vec::new());
                };
                let params: serde_json::Value =
                    serde_json::from_str(&params).expect("CDP params are JSON");
                // Tab creation also arms the media probe (`codec_fallback::arm_engine_tab`) from
                // a task of its own; it is no dialog capture, so it is left out here.
                let probe = crate::browser::codec_fallback::MEDIA_PROBE_SCRIPT;
                let media_probe = params["name"]
                    == crate::browser::codec_fallback::MEDIA_FALLBACK_BINDING
                    || params["source"] == probe
                    || params["expression"] == probe;
                if !media_probe {
                    recorded.lock().unwrap().push((method, params));
                }
                let result =
                    serde_json::json!({ "identifier": "1", "result": { "type": "undefined" } })
                        .to_string();
                Some(vec![EngineEvent::Devtools {
                    tab,
                    id,
                    ok: true,
                    result,
                }
                .to_line()])
            }),
        );
        let manager = Arc::clone(&app.state::<Arc<BrowserManager>>());
        // The sink handles `created` synchronously, so anything it sent is already recorded.
        let sink = cef_event_sink(app.handle().clone(), Arc::clone(&manager));
        sink(
            "armed-by-agent-profile",
            EngineEvent::Created {
                tab: "armed-by-agent".into(),
                handle: 1,
            },
        );
        assert!(
            calls.lock().unwrap().is_empty(),
            "tab creation must not install dialog capture"
        );

        let executor = GuiBrowserCommandExecutor::new(app.handle().clone(), manager);
        let get_state = |lease_epoch: Option<&str>| BrowserCommandContext {
            browser_id: "armed-by-agent".into(),
            command: "getState".into(),
            lease_epoch: lease_epoch.map(str::to_string),
            ..Default::default()
        };
        // A remote viewer's read is no agent at work.
        executor
            .execute(get_state(None))
            .await
            .expect("viewer getState");
        assert!(
            calls.lock().unwrap().is_empty(),
            "a viewer read must not install dialog capture"
        );
        for _ in 0..2 {
            executor
                .execute(get_state(Some("1")))
                .await
                .expect("driver getState");
        }
        let calls = calls.lock().unwrap().clone();
        let methods: Vec<&str> = calls.iter().map(|(method, _)| method.as_str()).collect();
        assert_eq!(
            methods,
            ["Page.addScriptToEvaluateOnNewDocument", "Runtime.evaluate"],
            "armed exactly once"
        );
        assert!(
            calls[0].1["source"]
                .as_str()
                .unwrap_or_default()
                .contains("__ferryxDialogCapture"),
            "the installed script is the dialog capture"
        );
        crate::browser::cef_engine::fake::remove("armed-by-agent-profile");
        crate::browser::agent::cef_backend::forget("armed-by-agent");
    }
}
