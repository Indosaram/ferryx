//! Linux WebKitGTK trusted input: `GdkEvent`s built in process and delivered with
//! `gtk_widget_event` to the tab's webview widget, the way WebKit's own test runner
//! (`EventSenderProxyGtk`) drives WebKitGTK. WebKit turns them into the native web events a
//! real device produces, so the page sees `isTrusted === true`. Nothing goes through the X
//! server or the Wayland compositor, so it behaves the same under both, moves no real cursor,
//! and reaches no other widget or app. Text goes through WebKit's `InsertText` editing command,
//! which fires trusted `beforeinput`/`input` (no key events, as `Input.insertText` on an engine
//! tab).
//!
//! The pure parts below are GDK constants and arithmetic, so they are tested on every host;
//! the dispatch touches GTK only inside `with_webview`, on the GTK main thread.

use crate::browser::BrowserError;
use ferryx_browser_host::browser_input::ParsedKeypress;

/// `GdkModifierType` bits (gdk/gdktypes.h).
pub const SHIFT_MASK: u32 = 1 << 0;
pub const CONTROL_MASK: u32 = 1 << 2;
pub const MOD1_MASK: u32 = 1 << 3;
pub const BUTTON1_MASK: u32 = 1 << 8;
pub const META_MASK: u32 = 1 << 28;

/// The GDK keyval of a parsed key: X keysyms for named keys, `gdk_unicode_to_keyval` for a
/// character (Latin-1 maps to itself, everything else to `0x0100_0000 | codepoint`).
pub fn keyval(key: &str) -> Option<u32> {
    let named = match key {
        "Enter" => 0xff0d,
        "Tab" => 0xff09,
        "Escape" => 0xff1b,
        "Backspace" => 0xff08,
        "Delete" => 0xffff,
        "Home" => 0xff50,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "End" => 0xff57,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return None;
    };
    let code = u32::from(c);
    match code {
        0x20..=0x7e | 0xa0..=0xff => Some(code),
        0x00..=0x1f | 0x7f..=0x9f => None,
        _ => Some(0x0100_0000 | code),
    }
}

/// The `GdkModifierType` state of a keypress's modifiers. WebKitGTK reads `metaKey` from
/// `GDK_META_MASK`.
pub fn modifier_state(keypress: &ParsedKeypress) -> u32 {
    let mut state = 0;
    for (on, mask) in [
        (keypress.shift_key, SHIFT_MASK),
        (keypress.ctrl_key, CONTROL_MASK),
        (keypress.alt_key, MOD1_MASK),
        (keypress.meta_key, META_MASK),
    ] {
        if on {
            state |= mask;
        }
    }
    state
}

/// One GDK pointer event of a synthesized left click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerEvent {
    /// `GdkEventType`: 3 motion, 4 button press, 7 button release.
    pub event_type: i32,
    /// Milliseconds after the first event.
    pub offset_ms: u32,
    /// Modifier state before the event (button 1 held during a release).
    pub state: u32,
}

pub const MOTION_NOTIFY: i32 = 3;
pub const BUTTON_PRESS: i32 = 4;
pub const BUTTON_RELEASE: i32 = 7;

/// The click-target check of `click`, pure so the commit-or-typed-refusal guarantee is tested on
/// every host: a trusted click is hit-tested where it lands, so a hidden tab (unmapped or
/// invisible) is the typed `tab_hidden` refusal (never a silent no-op, never a generic failure)
/// and an in-view point on a visible tab commits. `width`/`height` are the widget allocation in
/// logical pixels; returns the point in widget coordinates.
pub fn click_target(
    hidden: bool,
    x: f64,
    y: f64,
    zoom: f64,
    width: f64,
    height: f64,
) -> Result<(f64, f64), BrowserError> {
    if hidden {
        return Err(BrowserError::AutomationUnsupported(
            crate::browser::agent::limits::AutomationLimit::TabHidden,
        ));
    }
    super::css_to_view(x, y, zoom, width, height, true).ok_or_else(|| {
        BrowserError::AutomationFailed("the click point is outside the tab's visible page".into())
    })
}

/// The pointer events of a left click with `count` clicks: a motion to the point, then a
/// press/release pair per click a few ms apart. WebKitGTK counts clicks itself from the pairs'
/// time and position (it ignores GTK's extra `GDK_2BUTTON_PRESS`), so none is sent.
pub fn click_events(count: u32) -> Vec<PointerEvent> {
    let mut events = vec![PointerEvent {
        event_type: MOTION_NOTIFY,
        offset_ms: 0,
        state: 0,
    }];
    for click in 0..count.max(1) {
        let at = 5 + click * 20;
        events.push(PointerEvent {
            event_type: BUTTON_PRESS,
            offset_ms: at,
            state: 0,
        });
        events.push(PointerEvent {
            event_type: BUTTON_RELEASE,
            offset_ms: at + 5,
            state: BUTTON1_MASK,
        });
    }
    events
}

/// A widget-local point mapped into the coordinates of the `GdkWindow` the event is sent to:
/// a widget with its own window gets widget coordinates, one drawing into its parent's window
/// is offset by its allocation.
pub fn window_point(
    widget_point: (f64, f64),
    has_window: bool,
    allocation: (i32, i32),
) -> (f64, f64) {
    if has_window {
        widget_point
    } else {
        (
            widget_point.0 + f64::from(allocation.0),
            widget_point.1 + f64::from(allocation.1),
        )
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod dispatch_impl {
    use gtk::glib::{
        self,
        translate::{ToGlibPtr, ToGlibPtrMut},
    };
    use gtk::prelude::*;

    /// `GDK_BUTTON1_MASK` through `GDK_BUTTON5_MASK`.
    const BUTTONS_MASK: u32 = 0b1_1111 << 8;
    /// WebKitGTK filters a key press through its input method before the page sees it, so a
    /// release delivered in the same main-loop turn reaches the page before the keydown. The
    /// release goes out this long after the press, on a later turn.
    const KEY_RELEASE_DELAY_MS: u32 = 20;

    use super::super::{await_ui, ui_channel, user_busy_error, Step, UiReply};
    use super::*;
    use crate::browser::BrowserError;

    fn failed(message: &str) -> BrowserError {
        BrowserError::AutomationFailed(message.into())
    }

    /// The tab's widget, its window and the seat devices, refusing an unrealized webview and a
    /// moment the user holds a mouse button over it.
    struct Target {
        widget: gtk::Widget,
        window: gdk::Window,
        pointer: gdk::Device,
        keyboard: Option<gdk::Device>,
    }

    fn target(view: &webkit2gtk::WebView) -> Result<Target, BrowserError> {
        let widget: gtk::Widget = view.clone().upcast();
        let window = widget
            .window()
            .ok_or_else(|| failed("the tab's webview is not realized"))?;
        let seat = widget
            .display()
            .default_seat()
            .ok_or_else(|| failed("the display has no input seat"))?;
        let pointer = seat
            .pointer()
            .ok_or_else(|| failed("the input seat has no pointer"))?;
        let (_, _, _, mask) = window.device_position(&pointer);
        if mask.bits() & BUTTONS_MASK != 0 {
            return Err(user_busy_error());
        }
        Ok(Target {
            widget,
            window,
            pointer,
            keyboard: seat.keyboard(),
        })
    }

    fn now_ms() -> u32 {
        (glib::monotonic_time() / 1000) as u32
    }

    fn click(view: &webkit2gtk::WebView, x: f64, y: f64, count: u32) -> Result<(), BrowserError> {
        use webkit2gtk::WebViewExt;
        let target = target(view)?;
        let allocation = target.widget.allocation();
        let zoom = view.zoom_level();
        // A click is hit-tested where it lands: a hidden tab has nowhere for it to go, so the
        // refusal (typed `tab_hidden`) is decided before any event is built.
        let point = super::click_target(
            !target.widget.is_visible() || !target.widget.is_mapped(),
            x,
            y,
            zoom,
            f64::from(allocation.width()),
            f64::from(allocation.height()),
        )?;
        let (wx, wy) = window_point(
            point,
            target.widget.has_window(),
            (allocation.x(), allocation.y()),
        );
        let (root_x, root_y) = target.window.root_coords(wx as i32, wy as i32);
        let base = now_ms();
        for spec in click_events(count) {
            let event_type = match spec.event_type {
                MOTION_NOTIFY => gdk::EventType::MotionNotify,
                BUTTON_PRESS => gdk::EventType::ButtonPress,
                _ => gdk::EventType::ButtonRelease,
            };
            let mut event = gdk::Event::new(event_type);
            event.set_device(Some(&target.pointer));
            // SAFETY: `event` is a freshly allocated GdkEvent of the matching union member; the
            // window field takes a full reference, released by gdk_event_free on drop.
            unsafe {
                let raw: *mut gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
                let window: *mut gdk::ffi::GdkWindow = target.window.to_glib_full();
                if spec.event_type == MOTION_NOTIFY {
                    let motion = &mut (*raw).motion;
                    motion.window = window;
                    motion.send_event = 0;
                    motion.time = base.wrapping_add(spec.offset_ms);
                    (motion.x, motion.y) = (wx, wy);
                    (motion.x_root, motion.y_root) = (f64::from(root_x), f64::from(root_y));
                    motion.state = spec.state;
                } else {
                    let button = &mut (*raw).button;
                    button.window = window;
                    button.send_event = 0;
                    button.time = base.wrapping_add(spec.offset_ms);
                    (button.x, button.y) = (wx, wy);
                    (button.x_root, button.y_root) = (f64::from(root_x), f64::from(root_y));
                    button.state = spec.state;
                    button.button = 1;
                }
            }
            target.widget.event(&event);
        }
        Ok(())
    }

    type Done = UiReply;

    /// Presses the key now and releases it `KEY_RELEASE_DELAY_MS` later, reporting to `done`
    /// once the release is delivered (or at once when the press is refused).
    fn key(
        view: &webkit2gtk::WebView,
        keypress: &ferryx_browser_host::browser_input::ParsedKeypress,
        done: Done,
    ) {
        let pressed = (|| {
            let target = target(view)?;
            let keyval = keyval(&keypress.key).ok_or_else(|| {
                BrowserError::PlatformUnsupported(format!("no GDK keyval for '{}'", keypress.key))
            })?;
            let keymap = gdk::Keymap::for_display(&target.widget.display())
                .ok_or_else(|| failed("the display has no keymap"))?;
            // A key the layout cannot produce still has a keyval; its hardware code is then 0, as
            // for input-method text.
            let hardware = keymap
                .entries_for_keyval(keyval)
                .first()
                .map(|entry| entry.keycode() as u16)
                .unwrap_or(0);
            // Keys travel the path a real keystroke takes (toplevel window -> its focus widget),
            // so the tab's webview must be that focus widget.
            if !target.widget.has_focus() {
                target.widget.grab_focus();
            }
            let key = KeyEvent {
                keyval,
                hardware,
                state: modifier_state(keypress),
                time: now_ms(),
            };
            deliver_key(&target, gdk::EventType::KeyPress, &key);
            Ok((target, key))
        })();
        match pressed {
            Ok((target, key)) => {
                glib::timeout_add_local_once(
                    std::time::Duration::from_millis(u64::from(KEY_RELEASE_DELAY_MS)),
                    move || {
                        let release = KeyEvent {
                            time: key.time.wrapping_add(KEY_RELEASE_DELAY_MS),
                            ..key
                        };
                        deliver_key(&target, gdk::EventType::KeyRelease, &release);
                        done.send(Ok(()));
                    },
                );
            }
            Err(error) => {
                done.send(Err(error));
            }
        }
    }

    #[derive(Clone, Copy)]
    struct KeyEvent {
        keyval: u32,
        hardware: u16,
        state: u32,
        time: u32,
    }

    /// Delivers a key through `gtk_main_do_event` on the toplevel's window, as GDK delivers a real
    /// keystroke. Handing it to the widget with `gtk_widget_event` instead got it dispatched a second
    /// time from the main loop under the default input method module, so the page saw every keyup
    /// twice (measured on WebKitGTK 4.1 under X11; `GTK_IM_MODULE=gtk-im-context-none` hid it).
    fn deliver_key(target: &Target, event_type: gdk::EventType, key: &KeyEvent) {
        let window = target
            .widget
            .toplevel()
            .and_then(|toplevel| toplevel.window())
            .unwrap_or_else(|| target.window.clone());
        let mut event = gdk::Event::new(event_type);
        if let Some(keyboard) = &target.keyboard {
            event.set_device(Some(keyboard));
        }
        // SAFETY: as for the pointer events; `string` stays null (length 0), which
        // gdk_event_free accepts and WebKit does not read.
        unsafe {
            let raw: *mut gdk::ffi::GdkEvent = event.to_glib_none_mut().0;
            let fields = &mut (*raw).key;
            fields.window = window.to_glib_full();
            fields.send_event = 0;
            fields.time = key.time;
            fields.state = key.state;
            fields.keyval = key.keyval;
            fields.hardware_keycode = key.hardware;
            fields.group = 0;
        }
        gtk::main_do_event(&mut event);
    }

    fn insert_text(view: &webkit2gtk::WebView, text: &str) -> Result<(), BrowserError> {
        use webkit2gtk::WebViewExt;
        target(view)?;
        view.execute_editing_command_with_argument("InsertText", text);
        Ok(())
    }

    /// Dispatches one step to the tab's WebKitGTK widget on the GTK main thread.
    pub(crate) async fn dispatch<R: tauri::Runtime>(
        webview: &tauri::Webview<R>,
        step: Step,
    ) -> Result<(), BrowserError> {
        if let Step::Key(keypress) = &step {
            if keyval(&keypress.key).is_none() {
                return Err(BrowserError::PlatformUnsupported(format!(
                    "no GDK keyval for '{}'",
                    keypress.key
                )));
            }
        }
        let (reply, wait) = ui_channel();
        webview
            .with_webview(move |platform| {
                if !reply.begin() {
                    return;
                }
                let view = platform.inner();
                let outcome = match &step {
                    Step::Click { x, y, count } => click(&view, *x, *y, *count),
                    Step::Key(keypress) => return key(&view, keypress, reply),
                    Step::InsertText(text) => insert_text(&view, text),
                };
                reply.send(outcome);
            })
            .map_err(|error| BrowserError::AutomationFailed(error.to_string()))?;
        await_ui(wait, "input in WebKitGTK").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_browser_host::browser_input::parse_keypress;

    #[test]
    fn keys_map_to_gdk_keyvals() {
        assert_eq!(keyval("Enter"), Some(0xff0d));
        assert_eq!(keyval("ArrowLeft"), Some(0xff51));
        assert_eq!(keyval("Delete"), Some(0xffff));
        assert_eq!(keyval("a"), Some(u32::from('a')));
        assert_eq!(keyval("+"), Some(u32::from('+')));
        assert_eq!(
            keyval("ñ"),
            Some(0xf1),
            "Latin-1 keyvals are the code point"
        );
        assert_eq!(keyval("한"), Some(0x0100_0000 | u32::from('한')));
        assert_eq!(keyval("\u{7}"), None);
        assert_eq!(keyval("Hyper"), None);
    }

    #[test]
    fn modifiers_map_to_the_gdk_state_webkit_reads() {
        let state = modifier_state(&parse_keypress("Meta+Alt+Control+Shift+Tab").unwrap());
        assert_eq!(state, SHIFT_MASK | CONTROL_MASK | MOD1_MASK | META_MASK);
        assert_eq!(modifier_state(&parse_keypress("a").unwrap()), 0);
    }

    #[test]
    fn a_double_click_is_two_press_release_pairs_after_one_motion() {
        let events = click_events(2);
        let types: Vec<i32> = events.iter().map(|event| event.event_type).collect();
        assert_eq!(
            types,
            [
                MOTION_NOTIFY,
                BUTTON_PRESS,
                BUTTON_RELEASE,
                BUTTON_PRESS,
                BUTTON_RELEASE
            ]
        );
        assert!(events
            .windows(2)
            .all(|pair| pair[0].offset_ms < pair[1].offset_ms));
        // A release reports button 1 as held before it, as GDK does.
        assert_eq!(events[2].state, BUTTON1_MASK);
        assert_eq!(events[1].state, 0);
    }

    #[test]
    fn a_windowless_widget_is_offset_by_its_allocation() {
        assert_eq!(window_point((10.0, 20.0), true, (100, 50)), (10.0, 20.0));
        assert_eq!(window_point((10.0, 20.0), false, (100, 50)), (110.0, 70.0));
    }

    #[test]
    fn a_background_tab_click_is_the_typed_tab_hidden_refusal_and_builds_no_event() {
        // The commit-or-typed-refusal guarantee (act-semantics.md): a trusted click on a hidden
        // tab cannot commit (it is hit-tested where it lands), so it must refuse with the typed
        // `tab_hidden` code before any event is built - never a silent no-op, never a generic
        // AutomationFailed. Under X11 and Wayland alike the visibility gate is the same widget
        // check, so the verdict is identical on both.
        let error = click_target(true, 40.0, 12.0, 1.0, 800.0, 600.0)
            .expect_err("a hidden tab cannot be hit-tested");
        assert_eq!(
            error,
            BrowserError::AutomationUnsupported(
                crate::browser::agent::limits::AutomationLimit::TabHidden
            )
        );
        let ipc = ferryx_foundation::ipc_error::IpcError::from(error);
        assert_eq!(
            ipc.code,
            ferryx_foundation::ipc_error::IpcErrorCode::Unsupported
        );
        assert_eq!(
            ipc.details,
            Some(serde_json::json!({ "reason": "tab_hidden" }))
        );
    }

    #[test]
    fn a_visible_tab_click_commits_at_the_widget_point() {
        assert_eq!(
            click_target(false, 100.0, 50.0, 2.0, 800.0, 600.0).unwrap(),
            (200.0, 100.0)
        );
        let outside =
            click_target(false, 900.0, 50.0, 1.0, 800.0, 600.0).expect_err("outside the view");
        assert!(matches!(outside, BrowserError::AutomationFailed(_)));
    }
}
