//! macOS WKWebView trusted input: AppKit `NSEvent`s delivered to the webview's own responder
//! methods, never posted through the window server (`CGEventPost`), so the user's cursor stays
//! where it is and no other window or app receives the event. WebKit turns them into the same
//! `NativeWebMouseEvent` / `NativeWebKeyboardEvent` a real event produces, so the page sees
//! `isTrusted === true`. Text goes through `insertText:replacementRange:`, WebKit's
//! `NSTextInputClient` entry for committed text.
//!
//! Everything that touches AppKit runs inside `with_webview`, on the main thread.

use crate::browser::BrowserError;
use crate::ipc::browser::ParsedKeypress;

/// One AppKit mouse event of a synthesized click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Moved,
    Down,
    Up,
}

/// The mouse events of one left click with `count` clicks: a move to the point, then a
/// down/up pair per click carrying its running click count (AppKit reports a double click as
/// a second down with `clickCount` 2).
pub fn click_events(count: u32) -> Vec<(MouseKind, isize)> {
    let mut events = vec![(MouseKind::Moved, 0)];
    for click in 1..=count.max(1) {
        events.push((MouseKind::Down, click as isize));
        events.push((MouseKind::Up, click as isize));
    }
    events
}

/// The AppKit form of a keypress: the characters the key produces and its virtual key code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySpec {
    pub characters: String,
    pub key_code: u16,
    pub command: bool,
    pub control: bool,
    pub option: bool,
    pub shift: bool,
}

/// US ANSI virtual key code of a printable ASCII character, and whether it is the shifted
/// symbol of its key.
fn ansi_key(c: char) -> Option<(u16, bool)> {
    const BASE: &[(char, u16)] = &[
        ('a', 0),
        ('s', 1),
        ('d', 2),
        ('f', 3),
        ('h', 4),
        ('g', 5),
        ('z', 6),
        ('x', 7),
        ('c', 8),
        ('v', 9),
        ('b', 11),
        ('q', 12),
        ('w', 13),
        ('e', 14),
        ('r', 15),
        ('y', 16),
        ('t', 17),
        ('1', 18),
        ('2', 19),
        ('3', 20),
        ('4', 21),
        ('6', 22),
        ('5', 23),
        ('=', 24),
        ('9', 25),
        ('7', 26),
        ('-', 27),
        ('8', 28),
        ('0', 29),
        (']', 30),
        ('o', 31),
        ('u', 32),
        ('[', 33),
        ('i', 34),
        ('p', 35),
        ('l', 37),
        ('j', 38),
        ('\'', 39),
        ('k', 40),
        (';', 41),
        ('\\', 42),
        (',', 43),
        ('/', 44),
        ('n', 45),
        ('m', 46),
        ('.', 47),
        (' ', 49),
        ('`', 50),
    ];
    const SHIFTED: &[(char, char)] = &[
        ('!', '1'),
        ('@', '2'),
        ('#', '3'),
        ('$', '4'),
        ('%', '5'),
        ('^', '6'),
        ('&', '7'),
        ('*', '8'),
        ('(', '9'),
        (')', '0'),
        ('_', '-'),
        ('+', '='),
        ('{', '['),
        ('}', ']'),
        ('|', '\\'),
        (':', ';'),
        ('"', '\''),
        ('<', ','),
        ('>', '.'),
        ('?', '/'),
        ('~', '`'),
    ];
    let lookup = |c: char| {
        BASE.iter()
            .find(|(key, _)| *key == c)
            .map(|(_, code)| *code)
    };
    if c.is_ascii_uppercase() {
        return lookup(c.to_ascii_lowercase()).map(|code| (code, true));
    }
    if let Some((_, base)) = SHIFTED.iter().find(|(symbol, _)| *symbol == c) {
        return lookup(*base).map(|code| (code, true));
    }
    lookup(c).map(|code| (code, false))
}

/// The AppKit key event of a keypress: named keys use AppKit's function-key characters, a
/// printable ASCII key its US ANSI key code (a shifted symbol holds Shift). `None` for a key
/// with no key code on that layout (`ñ`): typing it is `insertText`, not a keypress.
pub fn key_spec(keypress: &ParsedKeypress) -> Option<KeySpec> {
    let (characters, key_code, implied_shift) = match keypress.key.as_str() {
        "ArrowUp" => ('\u{f700}', 126, false),
        "ArrowDown" => ('\u{f701}', 125, false),
        "ArrowLeft" => ('\u{f702}', 123, false),
        "ArrowRight" => ('\u{f703}', 124, false),
        "Home" => ('\u{f729}', 115, false),
        "End" => ('\u{f72b}', 119, false),
        "PageUp" => ('\u{f72c}', 116, false),
        "PageDown" => ('\u{f72d}', 121, false),
        "Backspace" => ('\u{8}', 51, false),
        "Delete" => ('\u{f728}', 117, false),
        "Enter" => ('\r', 36, false),
        "Escape" => ('\u{1b}', 53, false),
        "Tab" => ('\t', 48, false),
        single => {
            let mut chars = single.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            let (code, shifted) = ansi_key(c)?;
            (c, code, shifted)
        }
    };
    Some(KeySpec {
        characters: characters.to_string(),
        key_code,
        command: keypress.meta_key,
        control: keypress.ctrl_key,
        option: keypress.alt_key,
        shift: keypress.shift_key || implied_shift,
    })
}

/// The click-target check of `click`, pure so the commit-or-typed-refusal guarantee is tested on
/// every host: a trusted click is hit-tested where it lands, so a hidden tab is the typed
/// `tab_hidden` refusal (never a silent no-op, never a generic failure) and an in-view point on a
/// visible tab commits.
pub fn click_target(
    hidden: bool,
    x: f64,
    y: f64,
    zoom: f64,
    width: f64,
    height: f64,
    flipped: bool,
) -> Result<(f64, f64), BrowserError> {
    if hidden {
        return Err(BrowserError::AutomationUnsupported(
            crate::browser::agent::limits::AutomationLimit::TabHidden,
        ));
    }
    super::css_to_view(x, y, zoom, width, height, flipped).ok_or_else(|| {
        BrowserError::AutomationFailed("the click point is outside the tab's visible page".into())
    })
}

#[cfg(target_os = "macos")]
pub(crate) mod dispatch_impl {
    use objc2::{msg_send, MainThreadMarker};
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType, NSView};
    use objc2_foundation::{NSPoint, NSProcessInfo, NSRange, NSString};
    use objc2_web_kit::WKWebView;

    use super::super::{await_ui, ui_channel, user_busy_error, Step};
    use super::{click_events, key_spec, KeySpec, MouseKind};
    use crate::browser::BrowserError;

    /// `NSNotFound`: "no replacement range", insert at the selection.
    const NOT_FOUND: usize = isize::MAX as usize;

    fn failed(message: &str) -> BrowserError {
        BrowserError::AutomationFailed(message.into())
    }

    fn modifiers(spec: &KeySpec) -> NSEventModifierFlags {
        let mut flags = NSEventModifierFlags::empty();
        for (on, flag) in [
            (spec.command, NSEventModifierFlags::Command),
            (spec.control, NSEventModifierFlags::Control),
            (spec.option, NSEventModifierFlags::Option),
            (spec.shift, NSEventModifierFlags::Shift),
        ] {
            if on {
                flags.insert(flag);
            }
        }
        flags
    }

    /// The view's window number, refusing a moment the user holds a mouse button.
    fn target(view: &WKWebView) -> Result<isize, BrowserError> {
        if NSEvent::pressedMouseButtons() != 0 {
            return Err(user_busy_error());
        }
        let window = view
            .window()
            .ok_or_else(|| failed("the tab's webview is not in a window"))?;
        Ok(window.windowNumber())
    }

    fn click(view: &WKWebView, x: f64, y: f64, count: u32) -> Result<(), BrowserError> {
        let window_number = target(view)?;
        let nsview: &NSView = view;
        let bounds = nsview.bounds();
        // SAFETY: plain property reads on the main-thread WKWebView.
        let zoom = unsafe { view.pageZoom() * view.magnification() };
        // A click is hit-tested where it lands: a hidden tab has nowhere for it to go, so the
        // refusal (typed `tab_hidden`) is decided before any event is built.
        let (vx, vy) = super::click_target(
            nsview.isHiddenOrHasHiddenAncestor(),
            x,
            y,
            zoom,
            bounds.size.width,
            bounds.size.height,
            nsview.isFlipped(),
        )?;
        let location = nsview.convertPoint_toView(
            NSPoint {
                x: bounds.origin.x + vx,
                y: bounds.origin.y + vy,
            },
            None,
        );
        let uptime = NSProcessInfo::processInfo().systemUptime();
        for (index, (kind, clicks)) in click_events(count).into_iter().enumerate() {
            let event_type = match kind {
                MouseKind::Moved => NSEventType::MouseMoved,
                MouseKind::Down => NSEventType::LeftMouseDown,
                MouseKind::Up => NSEventType::LeftMouseUp,
            };
            let pressure = if kind == MouseKind::Down { 1.0 } else { 0.0 };
            let event = NSEvent::mouseEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_clickCount_pressure(
                event_type,
                location,
                NSEventModifierFlags::empty(),
                // A few ms apart so the sequence reads as one quick gesture.
                uptime + index as f64 * 0.005,
                window_number,
                None,
                0,
                clicks,
                pressure,
            )
            .ok_or_else(|| failed("AppKit could not create the mouse event"))?;
            match kind {
                MouseKind::Moved => view.mouseMoved(&event),
                MouseKind::Down => view.mouseDown(&event),
                MouseKind::Up => view.mouseUp(&event),
            }
        }
        Ok(())
    }

    fn key(view: &WKWebView, spec: &KeySpec) -> Result<(), BrowserError> {
        let window_number = target(view)?;
        let characters = NSString::from_str(&spec.characters);
        let flags = modifiers(spec);
        let uptime = NSProcessInfo::processInfo().systemUptime();
        let make = |event_type, offset: f64| {
            NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                event_type,
                NSPoint { x: 0.0, y: 0.0 },
                flags,
                uptime + offset,
                window_number,
                None,
                &characters,
                &characters,
                false,
                spec.key_code,
            )
            .ok_or_else(|| failed("AppKit could not create the key event"))
        };
        let down = make(NSEventType::KeyDown, 0.0)?;
        let up = make(NSEventType::KeyUp, 0.005)?;
        view.keyDown(&down);
        view.keyUp(&up);
        Ok(())
    }

    fn insert_text(view: &WKWebView, text: &str) -> Result<(), BrowserError> {
        target(view)?;
        let text = NSString::from_str(text);
        let range = NSRange {
            location: NOT_FOUND,
            length: 0,
        };
        // SAFETY: WKWebView implements NSTextInputClient's `insertText:replacementRange:`;
        // called on the main thread with a live NSString and a by-value range.
        let () = unsafe { msg_send![view, insertText: &*text, replacementRange: range] };
        Ok(())
    }

    /// Dispatches one step to the tab's WKWebView on the main thread.
    pub(crate) async fn dispatch<R: tauri::Runtime>(
        webview: &tauri::Webview<R>,
        step: Step,
    ) -> Result<(), BrowserError> {
        // Translate before going to the main thread, so an unmapped key is refused in place.
        let mapped = match &step {
            Step::Key(keypress) => Some(key_spec(keypress).ok_or_else(|| {
                BrowserError::PlatformUnsupported(format!(
                    "macOS has no key code for '{}' on the US layout; type it as text instead",
                    keypress.key
                ))
            })?),
            _ => None,
        };
        let (reply, wait) = ui_channel();
        webview
            .with_webview(move |platform| {
                // `with_webview` runs this on the main thread.
                debug_assert!(MainThreadMarker::new().is_some());
                if !reply.begin() {
                    return;
                }
                // SAFETY: the platform handle is this app-owned tab's WKWebView, alive for the
                // duration of the closure; the events are retained locally and never escape.
                let view: &WKWebView = unsafe { &*platform.inner().cast() };
                let outcome = match (&step, &mapped) {
                    (Step::Click { x, y, count }, _) => click(view, *x, *y, *count),
                    (Step::Key(_), Some(spec)) => key(view, spec),
                    (Step::InsertText(text), _) => insert_text(view, text),
                    (Step::Key(_), None) => Err(failed("unmapped key")),
                };
                reply.send(outcome);
            })
            .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
        await_ui(wait, "input").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::browser::parse_keypress;

    fn spec(raw: &str) -> Option<KeySpec> {
        key_spec(&parse_keypress(raw).unwrap())
    }

    #[test]
    fn a_click_is_a_move_then_a_down_up_pair_per_click() {
        assert_eq!(
            click_events(2),
            [
                (MouseKind::Moved, 0),
                (MouseKind::Down, 1),
                (MouseKind::Up, 1),
                (MouseKind::Down, 2),
                (MouseKind::Up, 2)
            ]
        );
        assert_eq!(
            click_events(0),
            [
                (MouseKind::Moved, 0),
                (MouseKind::Down, 1),
                (MouseKind::Up, 1)
            ]
        );
    }

    #[test]
    fn named_keys_use_appkit_function_characters_and_keep_modifiers() {
        let meta_left = spec("Meta+ArrowLeft").expect("Meta+ArrowLeft");
        assert_eq!(
            (
                meta_left.characters.as_str(),
                meta_left.key_code,
                meta_left.command
            ),
            ("\u{f702}", 123, true)
        );
        let select = spec("Ctrl+Shift+ArrowRight").expect("Ctrl+Shift+ArrowRight");
        assert_eq!(
            (select.key_code, select.control, select.shift, select.option),
            (124, true, true, false)
        );
        let word = spec("Alt+Backspace").expect("Alt+Backspace");
        assert_eq!(
            (word.characters.as_str(), word.key_code, word.option),
            ("\u{8}", 51, true)
        );
        assert_eq!(spec("Meta+Delete").expect("Meta+Delete").key_code, 117);
        assert_eq!(spec("Enter").expect("Enter").characters, "\r");
    }

    #[test]
    fn printable_keys_use_their_ansi_key_code_and_shifted_symbols_hold_shift() {
        let a = spec("a").expect("a");
        assert_eq!(
            (a.characters.as_str(), a.key_code, a.shift),
            ("a", 0, false)
        );
        let upper = spec("A").expect("A");
        assert_eq!(
            (upper.characters.as_str(), upper.key_code, upper.shift),
            ("A", 0, true)
        );
        let select_all = spec("Meta+a").expect("Meta+a");
        assert_eq!((select_all.key_code, select_all.command), (0, true));
        let bang = spec("!").expect("!");
        assert_eq!((bang.key_code, bang.shift), (18, true));
        assert_eq!(spec("+").expect("+").key_code, 24);
        assert_eq!(spec(" ").expect("space").key_code, 49);
        // No key on the layout produces it: typed text, not a keypress.
        assert!(spec("ñ").is_none());
    }

    #[test]
    fn a_background_tab_click_is_the_typed_tab_hidden_refusal_and_builds_no_event() {
        // The commit-or-typed-refusal guarantee (act-semantics.md): a trusted click on a hidden
        // tab cannot commit (it is hit-tested where it lands), so it must refuse with the typed
        // `tab_hidden` code before any event is built - never a silent no-op, never a generic
        // AutomationFailed.
        let error = click_target(true, 40.0, 12.0, 1.0, 800.0, 600.0, false)
            .expect_err("a hidden tab cannot be hit-tested");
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
        assert_eq!(
            ipc.details,
            Some(serde_json::json!({ "reason": "tab_hidden" }))
        );
    }

    #[test]
    fn a_visible_tab_click_commits_at_the_view_point() {
        assert_eq!(
            click_target(false, 100.0, 50.0, 1.0, 800.0, 600.0, false).unwrap(),
            (100.0, 550.0)
        );
        // An in-view point with the refusal absent is the commit path; an out-of-view point is
        // the other typed failure, not a hidden-tab one.
        let outside = click_target(false, 900.0, 50.0, 1.0, 800.0, 600.0, false)
            .expect_err("outside the view");
        assert!(matches!(outside, BrowserError::AutomationFailed(_)));
    }
}
