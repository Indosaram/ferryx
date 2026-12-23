//! Input for off-screen Chromium tabs (a native Wayland session, see
//! `browser::cef_engine::wayland_osr`).
//!
//! The page's frames are shown on a subsurface that takes no input, so the browser pane's own
//! element in the app webview receives pointer, wheel, key and input-method events and sends
//! them here, in page (CSS) pixels relative to the pane. They go on to the tab's engine as
//! `osr-*` commands. The engine reports the page's cursor and caret back as the
//! [`BROWSER_OSR_CURSOR_EVENT`] and [`BROWSER_OSR_CARET_EVENT`] Tauri events.

use crate::ipc::error::IpcError;
use ferryx_browser_engine_protocol::{Command, ImeAction, KeyAction, MouseAction, MouseButton};
use serde::Deserialize;

/// `{ browserId, cursor }`: the CSS cursor an off-screen tab's page asks for.
pub const BROWSER_OSR_CURSOR_EVENT: &str = "browser_osr_cursor";
/// `{ browserId, x, y, width, height }`: where an off-screen tab's text caret is, in page pixels.
pub const BROWSER_OSR_CARET_EVENT: &str = "browser_osr_caret";
/// `{ browserId, requestId, x, y, items }`: an off-screen page requested a context menu.
pub const BROWSER_OSR_CONTEXT_MENU_EVENT: &str = "browser_osr_context_menu";

/// One input event from the pane, tagged by `kind`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum OffscreenInput {
    Mouse {
        action: MouseActionInput,
        x: f64,
        y: f64,
        button: MouseButtonInput,
        clicks: u32,
        modifiers: u32,
    },
    Wheel {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        modifiers: u32,
    },
    Key {
        action: KeyActionInput,
        key_code: i32,
        native_code: i32,
        character: u32,
        modifiers: u32,
    },
    Ime {
        action: ImeActionInput,
        #[serde(default)]
        text: String,
        #[serde(default)]
        start: u32,
        #[serde(default)]
        end: u32,
    },
    Focus {
        focused: bool,
    },
    ContextMenuSelect {
        request_id: u64,
        #[serde(default)]
        command_id: Option<i32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseActionInput {
    Move,
    Down,
    Up,
    Leave,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MouseButtonInput {
    None,
    Left,
    Middle,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum KeyActionInput {
    Down,
    Up,
    Char,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ImeActionInput {
    Set,
    Commit,
    Finish,
    Cancel,
}

/// A CSS-pixel coordinate as the engine's integer page pixel; NaN and infinities become 0.
fn pixel(value: f64) -> i32 {
    if value.is_finite() {
        value.round().clamp(i32::MIN as f64, i32::MAX as f64) as i32
    } else {
        0
    }
}

impl OffscreenInput {
    /// The engine command for this input to tab `tab`.
    pub fn command(self, tab: String) -> Command {
        match self {
            Self::Mouse {
                action,
                x,
                y,
                button,
                clicks,
                modifiers,
            } => Command::OsrMouse {
                tab,
                action: match action {
                    MouseActionInput::Move => MouseAction::Move,
                    MouseActionInput::Down => MouseAction::Down,
                    MouseActionInput::Up => MouseAction::Up,
                    MouseActionInput::Leave => MouseAction::Leave,
                },
                x: pixel(x),
                y: pixel(y),
                button: match button {
                    MouseButtonInput::None => MouseButton::None,
                    MouseButtonInput::Left => MouseButton::Left,
                    MouseButtonInput::Middle => MouseButton::Middle,
                    MouseButtonInput::Right => MouseButton::Right,
                },
                clicks: clicks.min(3),
                modifiers,
            },
            Self::Wheel {
                x,
                y,
                delta_x,
                delta_y,
                modifiers,
            } => Command::OsrWheel {
                tab,
                x: pixel(x),
                y: pixel(y),
                delta_x: pixel(delta_x),
                delta_y: pixel(delta_y),
                modifiers,
            },
            Self::Key {
                action,
                key_code,
                native_code,
                character,
                modifiers,
            } => Command::OsrKey {
                tab,
                action: match action {
                    KeyActionInput::Down => KeyAction::Down,
                    KeyActionInput::Up => KeyAction::Up,
                    KeyActionInput::Char => KeyAction::Char,
                },
                key_code,
                native_code,
                character: character.min(0xFFFF),
                modifiers,
            },
            Self::Ime {
                action,
                text,
                start,
                end,
            } => Command::OsrIme {
                tab,
                action: match action {
                    ImeActionInput::Set => ImeAction::Set { text, start, end },
                    ImeActionInput::Commit => ImeAction::Commit { text },
                    ImeActionInput::Finish => ImeAction::Finish,
                    ImeActionInput::Cancel => ImeAction::Cancel,
                },
            },
            Self::Focus { focused } => Command::OsrFocus { tab, focused },
            Self::ContextMenuSelect {
                request_id,
                command_id,
            } => Command::OsrContextMenuSelect {
                tab,
                request_id,
                command_id,
            },
        }
    }
}

/// Sends one input event to an off-screen Chromium tab.
#[tauri::command]
pub async fn cmd_browser_osr_input(
    browser_id: String,
    input: OffscreenInput,
) -> Result<(), IpcError> {
    crate::browser::cef_engine::offscreen_input(input.command(browser_id)).map_err(IpcError::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: serde_json::Value) -> OffscreenInput {
        serde_json::from_value(json).expect("input")
    }

    #[test]
    fn pane_events_become_engine_commands() {
        let mouse = parse(serde_json::json!({
            "kind": "mouse", "action": "down", "x": 10.6, "y": -2.2, "button": "right", "clicks": 7, "modifiers": 2
        }));
        assert_eq!(
            mouse.command("t".into()),
            Command::OsrMouse {
                tab: "t".into(),
                action: MouseAction::Down,
                x: 11,
                y: -2,
                button: MouseButton::Right,
                clicks: 3,
                modifiers: 2
            }
        );
        let wheel = parse(
            serde_json::json!({ "kind": "wheel", "x": 1, "y": 2, "deltaX": 0, "deltaY": -53.4, "modifiers": 0 }),
        );
        assert_eq!(
            wheel.command("t".into()),
            Command::OsrWheel {
                tab: "t".into(),
                x: 1,
                y: 2,
                delta_x: 0,
                delta_y: -53,
                modifiers: 0
            }
        );
        let key = parse(serde_json::json!({
            "kind": "key", "action": "char", "keyCode": 65, "nativeCode": 0, "character": 97, "modifiers": 0
        }));
        assert_eq!(
            key.command("t".into()),
            Command::OsrKey {
                tab: "t".into(),
                action: KeyAction::Char,
                key_code: 65,
                native_code: 0,
                character: 97,
                modifiers: 0
            }
        );
        let ime = parse(
            serde_json::json!({ "kind": "ime", "action": "set", "text": "한", "start": 1, "end": 1 }),
        );
        assert_eq!(
            ime.command("t".into()),
            Command::OsrIme {
                tab: "t".into(),
                action: ImeAction::Set {
                    text: "한".into(),
                    start: 1,
                    end: 1
                }
            }
        );
        let cancel = parse(serde_json::json!({ "kind": "ime", "action": "cancel" }));
        assert_eq!(
            cancel.command("t".into()),
            Command::OsrIme {
                tab: "t".into(),
                action: ImeAction::Cancel
            }
        );
        let focus = parse(serde_json::json!({ "kind": "focus", "focused": true }));
        assert_eq!(
            focus.command("t".into()),
            Command::OsrFocus {
                tab: "t".into(),
                focused: true
            }
        );
        let select = parse(serde_json::json!({
            "kind": "contextMenuSelect", "requestId": 7, "commandId": 110
        }));
        assert_eq!(
            select.command("t".into()),
            Command::OsrContextMenuSelect {
                tab: "t".into(),
                request_id: 7,
                command_id: Some(110),
            }
        );
        let cancel_menu = parse(serde_json::json!({
            "kind": "contextMenuSelect", "requestId": 8
        }));
        assert_eq!(
            cancel_menu.command("t".into()),
            Command::OsrContextMenuSelect {
                tab: "t".into(),
                request_id: 8,
                command_id: None,
            }
        );
        let null_cancel = parse(serde_json::json!({
            "kind": "contextMenuSelect", "requestId": 9, "commandId": null
        }));
        assert_eq!(
            null_cancel.command("t".into()),
            Command::OsrContextMenuSelect {
                tab: "t".into(),
                request_id: 9,
                command_id: None,
            }
        );
    }

    #[test]
    fn non_finite_coordinates_do_not_reach_the_engine() {
        assert_eq!(pixel(f64::NAN), 0);
        assert_eq!(pixel(f64::INFINITY), 0);
        assert_eq!(pixel(1e20), i32::MAX);
    }

    #[test]
    fn unknown_input_kinds_are_refused() {
        assert!(
            serde_json::from_value::<OffscreenInput>(serde_json::json!({ "kind": "touch" }))
                .is_err()
        );
        assert!(serde_json::from_value::<OffscreenInput>(serde_json::json!({
            "kind": "mouse", "action": "hover", "x": 0, "y": 0, "button": "left", "clicks": 1, "modifiers": 0
        }))
        .is_err());
    }
}
