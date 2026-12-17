//! Trusted (`isTrusted === true`) agent input for system-webview tabs.
//!
//! A Chromium engine tab gets trusted input from its DevTools API (`cef_backend`). A system
//! webview tab gets it from the platform's own input path, delivered to that one webview and
//! never posted globally, so the user's real cursor does not move and no other app sees it:
//!
//! - macOS WKWebView: AppKit `NSEvent`s handed straight to the view's responder methods
//!   (`mouseDown:`, `keyDown:`) and `insertText:replacementRange:` (`macos`).
//! - Windows WebView2: `CallDevToolsProtocolMethod` with `Input.dispatchMouseEvent`,
//!   `Input.dispatchKeyEvent` and `Input.insertText` (`windows`).
//! - Linux WebKitGTK: `GdkEvent`s delivered with `gtk_widget_event` to the webview widget, the
//!   way WebKit's own test runner drives it, plus WebKit's `InsertText` editing command
//!   (`linux`). This works under X11 and Wayland alike because no display-server injection is
//!   involved.
//!
//! The pure parts (coordinate mapping, action-to-event translation) live in each platform
//! file behind `cfg(any(target_os = ..., test))`, so every OS's translation is unit tested on
//! every host. The dispatching parts touch the native view only inside `with_webview`, which
//! runs on the UI (main) thread.
//!
//! Human takeover: each [`Step`] is preceded by `service::recheck_act` (a desktop reclaim or a
//! lost lease stops the act) and, on the UI thread, by a check that the user is not holding a
//! mouse button right now; a step never interleaves with a gesture the user is making.

use crate::browser::model::BrowserAutomationAction;
use crate::browser::BrowserError;
use crate::ipc::browser::ParsedKeypress;

#[cfg(any(target_os = "linux", test))]
pub(crate) mod linux;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod macos;
#[cfg(any(target_os = "windows", test))]
pub(crate) mod windows;

/// One unit of trusted input. A step is dispatched in one UI-thread turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// A left click (`count` 2 for a double click) at a viewport point in CSS pixels.
    Click { x: f64, y: f64, count: u32 },
    /// One key press and release with its modifiers.
    Key(ParsedKeypress),
    /// Text inserted at the focus as the platform's text input does it (no key events, the
    /// same as `Input.insertText` on an engine tab).
    InsertText(String),
}

/// The kind of a step, for the per-platform capability table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Click,
    Key,
    InsertText,
}

impl Step {
    pub fn kind(&self) -> StepKind {
        match self {
            Step::Click { .. } => StepKind::Click,
            Step::Key(_) => StepKind::Key,
            Step::InsertText(_) => StepKind::InsertText,
        }
    }
}

/// Whether `browser.act` on a system-webview tab of this build uses trusted input for a step
/// of this kind, as an engine tab's act does. `browser.native_input` uses every kind this
/// platform can dispatch whatever this says.
pub const fn act_uses_trusted(_kind: StepKind) -> bool {
    cfg!(any(
        target_os = "macos",
        target_os = "windows",
        target_os = "linux"
    ))
}

// Dispatch needs the real OS toolkit, so each platform's `dispatch` is a target-only module
// below; the cross-host `mod linux/macos/windows` above only carries the pure, testable parts.
#[cfg(target_os = "macos")]
pub(crate) use macos::dispatch_impl::dispatch;
#[cfg(target_os = "linux")]
pub(crate) use linux::dispatch_impl::dispatch;
#[cfg(target_os = "windows")]
pub(crate) use windows::dispatch_impl::dispatch;

/// The reason a system-webview tab has no trusted input on this build.
pub const UNSUPPORTED_REASON: &str =
    "trusted input for system-webview tabs supports macOS, Windows and Linux desktop builds only";

/// The refusal for a step dispatched while the user is pressing a mouse button: the agent
/// retries after the user lets go instead of interleaving with a human gesture.
pub fn user_busy_error() -> BrowserError {
    BrowserError::AutomationFailed(
        "the user is interacting with the browser (a mouse button is held); trusted input was not dispatched, retry once they let go"
            .into(),
    )
}

/// Validates a viewport click point and click count from an agent request.
pub fn click_step(
    x: Option<f64>,
    y: Option<f64>,
    count: Option<u32>,
) -> Result<Step, BrowserError> {
    let (Some(x), Some(y)) = (x, y) else {
        return Err(BrowserError::AutomationFailed(
            "native click needs finite numeric x and y".into(),
        ));
    };
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return Err(BrowserError::AutomationFailed(
            "native click coordinates must be finite and non-negative".into(),
        ));
    }
    Ok(Step::Click {
        x,
        y,
        count: count.unwrap_or(1).clamp(1, 3),
    })
}

/// The click count of an element action that clicks, if it is one.
pub fn clicks_of(action: &BrowserAutomationAction) -> Option<u32> {
    match action {
        BrowserAutomationAction::Click { .. } => Some(1),
        BrowserAutomationAction::Dblclick { .. } => Some(2),
        _ => None,
    }
}

/// Maps a viewport point in CSS pixels to a point in a view `width` x `height` (in the view's
/// own units: AppKit points, GTK logical pixels) whose content is scaled by `zoom` (page zoom
/// times any magnification). `flipped` is whether the view's y axis grows downward, as the
/// web's does; AppKit's default grows upward. `None` when the point falls outside the view,
/// where an event would land on something else.
pub fn css_to_view(
    x: f64,
    y: f64,
    zoom: f64,
    width: f64,
    height: f64,
    flipped: bool,
) -> Option<(f64, f64)> {
    if !(x.is_finite() && y.is_finite() && zoom.is_finite() && zoom > 0.0) {
        return None;
    }
    let (vx, vy) = (x * zoom, y * zoom);
    if vx < 0.0 || vy < 0.0 || vx >= width || vy >= height {
        return None;
    }
    Some((vx, if flipped { vy } else { height - vy }))
}

/// A page the trusted element act runs against: its page-world script evaluation and its
/// trusted dispatch. The production page is the tab's webview; tests substitute a recorder to
/// prove what is (and is not) dispatched.
pub(crate) trait TrustedPage {
    async fn eval(&self, script: String) -> Result<String, BrowserError>;
    async fn dispatch(&self, step: Step) -> Result<(), BrowserError>;
}

/// Runs a ref-addressed act with trusted input on a system-webview tab when this platform's act
/// uses it for the action: a click goes to the element's center (scrolled into view by the
/// page's `point` op, and only when nothing covers it), typing focuses the element, proves the
/// focus stayed there, then inserts the text. `Ok(false)` means no trusted form applies (or the
/// element is covered) and the caller runs the page-side action.
///
/// Every evaluation and step is preceded by `recheck`, so an act whose controller lost its
/// session or tab lease midway dispatches nothing further.
pub(crate) async fn act_element<P, C, U>(
    page: &P,
    action: &BrowserAutomationAction,
    expect: &str,
    recheck: &C,
    uses_trusted: &U,
) -> Result<bool, BrowserError>
where
    P: TrustedPage,
    C: Fn() -> Result<(), BrowserError>,
    U: Fn(StepKind) -> bool,
{
    use super::observe;
    if let (Some(count), Some(reference)) = (clicks_of(action), observe::action_reference(action)) {
        if !uses_trusted(StepKind::Click) {
            return Ok(false);
        }
        recheck()?;
        let raw = page
            .eval(observe::element_op_script(
                reference, expect, false, "point",
            ))
            .await?;
        let Some((x, y)) = observe::parse_point(&raw)? else {
            return Ok(false);
        };
        recheck()?;
        page.dispatch(Step::Click { x, y, count }).await?;
        return Ok(true);
    }
    if let BrowserAutomationAction::Type {
        reference: Some(reference),
        text,
    } = action
    {
        if !uses_trusted(StepKind::InsertText) {
            return Ok(false);
        }
        recheck()?;
        observe::parse_act(
            &page
                .eval(observe::element_op_script(
                    reference,
                    expect,
                    false,
                    "credentialCheck",
                ))
                .await?,
        )?;
        // Trusted insertion writes wherever the focus is: focus the element and prove the page
        // did not move the focus elsewhere before anything is inserted.
        recheck()?;
        observe::parse_act(
            &page
                .eval(observe::element_op_script(
                    reference,
                    expect,
                    false,
                    "focusBind",
                ))
                .await?,
        )?;
        recheck()?;
        page.dispatch(Step::InsertText(text.clone())).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Dispatches one trusted step to a system-webview tab's webview on this platform.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub async fn dispatch<R: tauri::Runtime>(
    webview: &tauri::Webview<R>,
    step: Step,
) -> Result<(), BrowserError> {
    #[cfg(target_os = "macos")]
    return macos::dispatch(webview, step).await;
    #[cfg(target_os = "windows")]
    return windows::dispatch(webview, step).await;
    #[cfg(target_os = "linux")]
    return linux::dispatch(webview, step).await;
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub async fn dispatch<R: tauri::Runtime>(
    _webview: &tauri::Webview<R>,
    _step: Step,
) -> Result<(), BrowserError> {
    Err(BrowserError::PlatformUnsupported(UNSUPPORTED_REASON.into()))
}

/// Waits for a UI-thread dispatch to report back.
#[cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]
pub(crate) async fn await_ui(
    receiver: tokio::sync::oneshot::Receiver<Result<(), BrowserError>>,
    what: &str,
) -> Result<(), BrowserError> {
    tokio::time::timeout(std::time::Duration::from_secs(5), receiver)
        .await
        .map_err(|_| {
            BrowserError::AutomationFailed(format!("trusted {what} timed out on the UI thread"))
        })?
        .map_err(|_| {
            BrowserError::AutomationFailed(format!("trusted {what} did not run on the UI thread"))
        })?
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn css_points_scale_by_zoom_and_flip_into_an_unflipped_view() {
        assert_eq!(
            css_to_view(100.0, 50.0, 1.0, 800.0, 600.0, true),
            Some((100.0, 50.0))
        );
        assert_eq!(
            css_to_view(100.0, 50.0, 1.25, 800.0, 600.0, true),
            Some((125.0, 62.5))
        );
        // AppKit's default view grows upward: CSS y 50 is 50 points below the top edge.
        assert_eq!(
            css_to_view(100.0, 50.0, 1.0, 800.0, 600.0, false),
            Some((100.0, 550.0))
        );
        assert_eq!(
            css_to_view(100.0, 50.0, 2.0, 800.0, 600.0, false),
            Some((200.0, 500.0))
        );
        // Outside the view (after zoom), or not a number, lands nowhere.
        assert_eq!(css_to_view(500.0, 10.0, 2.0, 800.0, 600.0, true), None);
        assert_eq!(css_to_view(10.0, 600.0, 1.0, 800.0, 600.0, true), None);
        assert_eq!(css_to_view(f64::NAN, 1.0, 1.0, 800.0, 600.0, true), None);
        assert_eq!(css_to_view(1.0, 1.0, 0.0, 800.0, 600.0, true), None);
    }

    #[test]
    fn click_requests_are_validated_and_their_count_clamped() {
        assert_eq!(
            click_step(Some(1.0), Some(2.0), None).unwrap(),
            Step::Click {
                x: 1.0,
                y: 2.0,
                count: 1
            }
        );
        assert_eq!(
            click_step(Some(1.0), Some(2.0), Some(9)).unwrap(),
            Step::Click {
                x: 1.0,
                y: 2.0,
                count: 3
            }
        );
        assert_eq!(
            click_step(Some(1.0), Some(2.0), Some(0)).unwrap(),
            Step::Click {
                x: 1.0,
                y: 2.0,
                count: 1
            }
        );
        assert!(click_step(None, Some(2.0), None).is_err());
        assert!(click_step(Some(-1.0), Some(2.0), None).is_err());
        assert!(click_step(Some(f64::INFINITY), Some(2.0), None).is_err());
    }

    #[test]
    fn act_uses_trusted_input_on_every_desktop_platform() {
        let all = [StepKind::Click, StepKind::Key, StepKind::InsertText];
        let desktop = cfg!(any(
            target_os = "macos",
            target_os = "windows",
            target_os = "linux"
        ));
        assert!(all.iter().all(|kind| act_uses_trusted(*kind) == desktop));
    }

    /// A page that answers each op from a table and records what reached it.
    struct Recorder {
        answers: Vec<(&'static str, &'static str)>,
        evals: RefCell<Vec<String>>,
        steps: RefCell<Vec<Step>>,
    }

    impl Recorder {
        fn new(answers: Vec<(&'static str, &'static str)>) -> Self {
            Self {
                answers,
                evals: RefCell::default(),
                steps: RefCell::default(),
            }
        }

        fn ops(&self) -> Vec<String> {
            self.evals.borrow().clone()
        }
    }

    impl TrustedPage for Recorder {
        async fn eval(&self, script: String) -> Result<String, BrowserError> {
            let payload = op_payload(&script);
            let op = payload["action"]["type"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            assert_eq!(
                payload["isolated"], false,
                "a webview tab runs observe.js in its own clean realm"
            );
            self.evals.borrow_mut().push(op.clone());
            let answer = self
                .answers
                .iter()
                .find(|(name, _)| *name == op)
                .map(|(_, answer)| *answer)
                .unwrap_or(r#"{"ok":true}"#);
            Ok(serde_json::to_string(answer).unwrap())
        }

        async fn dispatch(&self, step: Step) -> Result<(), BrowserError> {
            self.steps.borrow_mut().push(step);
            Ok(())
        }
    }

    fn op_payload(script: &str) -> serde_json::Value {
        let prefix = format!("({})(", crate::browser::agent::observe::OBSERVE_SOURCE);
        let json = script
            .strip_prefix(prefix.as_str())
            .and_then(|rest| rest.strip_suffix(')'))
            .expect("observe op");
        serde_json::from_str(json).expect("op JSON")
    }

    fn ok() -> Result<(), BrowserError> {
        Ok(())
    }

    fn all(_: StepKind) -> bool {
        true
    }

    #[tokio::test]
    async fn a_ref_click_is_a_trusted_click_at_the_element_center() {
        let page = Recorder::new(vec![("point", r#"{"ok":true,"point":{"x":40.5,"y":12}}"#)]);
        let click = BrowserAutomationAction::Dblclick {
            reference: "d1.1".into(),
        };
        assert!(act_element(&page, &click, "x", &ok, &all).await.unwrap());
        assert_eq!(page.ops(), ["point"]);
        assert_eq!(
            *page.steps.borrow(),
            [Step::Click {
                x: 40.5,
                y: 12.0,
                count: 2
            }]
        );
    }

    #[tokio::test]
    async fn a_covered_element_falls_back_to_the_page_action_without_input() {
        let page = Recorder::new(vec![("point", r#"{"ok":true,"point":null}"#)]);
        let click = BrowserAutomationAction::Click {
            reference: "d1.1".into(),
        };
        assert!(!act_element(&page, &click, "x", &ok, &all).await.unwrap());
        assert!(page.steps.borrow().is_empty());
    }

    #[tokio::test]
    async fn typing_checks_the_credential_then_binds_focus_then_inserts() {
        let page = Recorder::new(vec![]);
        let typed = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "héllo".into(),
        };
        assert!(act_element(&page, &typed, "x", &ok, &all).await.unwrap());
        assert_eq!(page.ops(), ["credentialCheck", "focusBind"]);
        assert_eq!(*page.steps.borrow(), [Step::InsertText("héllo".into())]);
    }

    #[tokio::test]
    async fn a_redirected_focus_dispatches_no_trusted_input() {
        let page = Recorder::new(vec![(
            "focusBind",
            r#"{"ok":false,"code":"BROWSER_FOCUS_REDIRECTED","message":"the page moved focus away from the addressed element"}"#,
        )]);
        let typed = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "secret-ish".into(),
        };
        let error = act_element(&page, &typed, "x", &ok, &all)
            .await
            .expect_err("focus was redirected");
        assert_eq!(
            error,
            BrowserError::AutomationFailed(
                "the page moved focus away from the addressed element".into()
            )
        );
        assert!(
            page.steps.borrow().is_empty(),
            "no text may be inserted after a redirected focus"
        );
    }

    #[tokio::test]
    async fn a_password_field_is_refused_before_focus_or_input() {
        let page = Recorder::new(vec![(
            "credentialCheck",
            r#"{"ok":false,"code":"BROWSER_CREDENTIAL_BLOCKED"}"#,
        )]);
        let typed = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "pw".into(),
        };
        let error = act_element(&page, &typed, "x", &ok, &all)
            .await
            .expect_err("password field");
        assert_eq!(
            crate::ipc::error::IpcError::from(error).code.to_string(),
            "BROWSER_CREDENTIAL_BLOCKED"
        );
        assert_eq!(page.ops(), ["credentialCheck"]);
        assert!(page.steps.borrow().is_empty());
    }

    #[tokio::test]
    async fn a_lost_lease_stops_the_act_before_any_input() {
        let page = Recorder::new(vec![("point", r#"{"ok":true,"point":{"x":1,"y":1}}"#)]);
        let calls = RefCell::new(0);
        // The lease holds for the point lookup and is gone by the time the click would go out.
        let recheck = || {
            *calls.borrow_mut() += 1;
            if *calls.borrow() > 1 {
                Err(BrowserError::AutomationFailed("lease lost".into()))
            } else {
                Ok(())
            }
        };
        let click = BrowserAutomationAction::Click {
            reference: "d1.1".into(),
        };
        assert!(act_element(&page, &click, "x", &recheck, &all)
            .await
            .is_err());
        assert!(page.steps.borrow().is_empty());
    }

    #[tokio::test]
    async fn a_platform_whose_act_keeps_dom_input_runs_no_trusted_step() {
        let page = Recorder::new(vec![]);
        let none = |_: StepKind| false;
        let click = BrowserAutomationAction::Click {
            reference: "d1.1".into(),
        };
        assert!(!act_element(&page, &click, "x", &ok, &none).await.unwrap());
        let typed = BrowserAutomationAction::Type {
            reference: Some("d1.2".into()),
            text: "a".into(),
        };
        assert!(!act_element(&page, &typed, "x", &ok, &none).await.unwrap());
        assert!(page.ops().is_empty() && page.steps.borrow().is_empty());
        // Actions with no trusted form are left to the page.
        let hover = BrowserAutomationAction::Hover {
            reference: "d1.1".into(),
        };
        assert!(!act_element(&page, &hover, "x", &ok, &all).await.unwrap());
    }
}
