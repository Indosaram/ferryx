//! Windows input injection through `SendInput`.
//!
//! Protocol v3 keeps the existing macOS `NSEvent.keyCode` values on the wire.
//! This module mirrors that physical-key table to Windows virtual-key values,
//! maps the v3 modifier bits (Option -> Alt, Command -> Windows), and supports
//! normalized absolute pointer motion, relative motion, buttons, and scrolling.
//!
//! CI validates the bindings and pure mapping tests. Runtime QA must confirm
//! behavior across keyboard layouts, mixed-DPI virtual desktops, UAC elevation,
//! and games that reject synthetic input.

use std::{collections::HashSet, io, mem::size_of};

use ferryx_rd_proto::{InputEvent, InputEventType};
use windows::Win32::UI::{
    Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
        VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN,
    },
    WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    },
};

use crate::modifier_keys::{is_modifier_key, KeyAction, ModifierKeys};
use crate::windows_logic::{
    build_windows_unicode_char_steps, build_windows_unicode_text_steps,
    macos_keycode_to_windows_key, vk_is_extended, WindowsUnicodeStep, WindowsWheelRemainder,
};
pub use crate::windows_logic::{
    macos_keycode_to_vk, normalize_absolute_pointer, vk_to_macos_keycode, wheel_data_from_scroll,
    TargetDisplay, VirtualDesktop,
};

pub struct WindowsInputInjector {
    gamepads: crate::gamepad_windows::Gamepads,
    target: TargetDisplay,
    desktop: VirtualDesktop,
    modifiers: ModifierKeys,
    // Ordinary keys and mouse buttons the peer is currently holding, so a
    // dropped session can release them instead of leaving them stuck.
    active_keys: HashSet<(u16, bool)>,
    active_buttons: HashSet<u8>,
    pending_surrogate: Option<u16>,
    wheel: WindowsWheelRemainder,
}

impl WindowsInputInjector {
    pub fn new(target: Option<TargetDisplay>) -> io::Result<Self> {
        let desktop = current_virtual_desktop()?;
        let target = target.unwrap_or_else(|| TargetDisplay::from_virtual_desktop(desktop));
        if target.width == 0 || target.height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target display dimensions must be non-zero",
            ));
        }
        Ok(Self {
            gamepads: crate::gamepad_windows::Gamepads::default(),
            target,
            desktop,
            modifiers: ModifierKeys::default(),
            active_keys: HashSet::new(),
            active_buttons: HashSet::new(),
            pending_surrogate: None,
            wheel: WindowsWheelRemainder::default(),
        })
    }

    /// Injects bulk UTF-8 Unicode text in one atomic `SendInput` batch,
    /// temporarily releasing any held non-Shift modifiers (`Ctrl`/`Alt`/`Win`)
    /// around the batch and keeping surrogate pairs paired together.
    pub fn inject_unicode_text(&mut self, text: &str) -> io::Result<()> {
        self.pending_surrogate = None;
        let steps = build_windows_unicode_text_steps(text, self.modifiers.held_keys());
        send_inputs(&unicode_step_inputs(&steps))
    }

    pub fn update_target(&mut self, target: TargetDisplay) {
        self.target = target;
    }

    pub fn refresh_virtual_desktop(&mut self) -> io::Result<()> {
        self.desktop = current_virtual_desktop()?;
        Ok(())
    }

    pub fn move_relative(&mut self, dx: i32, dy: i32) -> io::Result<()> {
        send_inputs(&[mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE)])
    }

    pub fn inject(&mut self, event: &InputEvent) -> io::Result<()> {
        if !event.x.is_finite()
            || !event.y.is_finite()
            || !event.scroll_dx.is_finite()
            || !event.scroll_dy.is_finite()
        {
            return Ok(());
        }
        match event.event_type {
            InputEventType::MouseMove
            | InputEventType::LeftMouseDragged
            | InputEventType::RightMouseDragged
            | InputEventType::LeftMouseDown
            | InputEventType::LeftMouseUp
            | InputEventType::RightMouseDown
            | InputEventType::RightMouseUp
            | InputEventType::MiddleMouseDown
            | InputEventType::MiddleMouseUp
            | InputEventType::PenMove
            | InputEventType::PenDown
            | InputEventType::PenUp => {
                let (x, y) =
                    normalize_absolute_pointer(event.x, event.y, self.target, self.desktop);
                let mut flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
                flags |= match event.event_type {
                    InputEventType::LeftMouseDown | InputEventType::PenDown => MOUSEEVENTF_LEFTDOWN,
                    InputEventType::LeftMouseUp | InputEventType::PenUp => MOUSEEVENTF_LEFTUP,
                    InputEventType::RightMouseDown => MOUSEEVENTF_RIGHTDOWN,
                    InputEventType::RightMouseUp => MOUSEEVENTF_RIGHTUP,
                    InputEventType::MiddleMouseDown => MOUSEEVENTF_MIDDLEDOWN,
                    InputEventType::MiddleMouseUp => MOUSEEVENTF_MIDDLEUP,
                    _ => MOUSE_EVENT_FLAGS(0),
                };
                match event.event_type {
                    InputEventType::LeftMouseDown | InputEventType::PenDown => {
                        self.active_buttons.insert(0);
                    }
                    InputEventType::LeftMouseUp | InputEventType::PenUp => {
                        self.active_buttons.remove(&0);
                    }
                    InputEventType::RightMouseDown => {
                        self.active_buttons.insert(1);
                    }
                    InputEventType::RightMouseUp => {
                        self.active_buttons.remove(&1);
                    }
                    InputEventType::MiddleMouseDown => {
                        self.active_buttons.insert(2);
                    }
                    InputEventType::MiddleMouseUp => {
                        self.active_buttons.remove(&2);
                    }
                    _ => {}
                }
                send_inputs(&[mouse_input(x, y, 0, flags)])
            }
            InputEventType::GamepadAxis
            | InputEventType::GamepadButtonDown
            | InputEventType::GamepadButtonUp => self.gamepads.inject(event),
            InputEventType::RelativeMove => {
                let dx = event.scroll_dx.round() as i32;
                let dy = event.scroll_dy.round() as i32;
                self.move_relative(dx, dy)
            }
            InputEventType::Reset => {
                self.gamepads.reset();
                let mut inputs = Vec::new();
                inputs.push(mouse_input(
                    0,
                    0,
                    0,
                    MOUSEEVENTF_LEFTUP | MOUSEEVENTF_RIGHTUP | MOUSEEVENTF_MIDDLEUP,
                ));
                for (vk, extended) in std::mem::take(&mut self.active_keys) {
                    inputs.push(key_input_with_extended(vk, extended, true));
                }
                self.modifiers.release_all();
                // Release both sides even if untracked: a modifier pressed before
                // this injector existed must not survive a reset.
                for vk in [
                    VK_LSHIFT,
                    VK_RSHIFT,
                    VK_LCONTROL,
                    VK_RCONTROL,
                    VK_LMENU,
                    VK_RMENU,
                    VK_LWIN,
                    VK_RWIN,
                ] {
                    inputs.push(key_input(vk.0, true));
                }
                self.active_buttons.clear();
                self.pending_surrogate = None;
                self.wheel.reset();
                send_inputs(&inputs)
            }
            InputEventType::ScrollWheel => {
                let mut inputs = Vec::with_capacity(2);
                // `SendInput(MOUSEEVENTF_WHEEL)` injects raw wheel direction directly
                // into Win32; do not invert on `ReverseMouseWheelDirection`.
                let (vertical, horizontal) = self.wheel.convert(
                    event.scroll_dx,
                    event.scroll_dy,
                    event.is_discrete_wheel(),
                    false,
                );
                if vertical != 0 {
                    inputs.push(mouse_input(0, 0, vertical as u32, MOUSEEVENTF_WHEEL));
                }
                if horizontal != 0 {
                    inputs.push(mouse_input(0, 0, horizontal as u32, MOUSEEVENTF_HWHEEL));
                }
                send_inputs(&inputs)
            }
            InputEventType::KeyDown | InputEventType::KeyUp => {
                let is_up = event.event_type == InputEventType::KeyUp;
                if is_modifier_key(event.key_code) {
                    let actions = self.modifiers.key_changed(event.key_code, !is_up);
                    return send_inputs(&modifier_inputs(&actions));
                }
                let mut inputs = Vec::with_capacity(6);
                if let Some((vk, extended)) = macos_keycode_to_windows_key(event.key_code) {
                    inputs.extend(modifier_inputs(&self.modifiers.sync(event.modifiers)));
                    if is_up {
                        self.active_keys.remove(&(vk, extended));
                    } else {
                        self.active_keys.insert((vk, extended));
                    }
                    inputs.push(key_input_with_extended(vk, extended, is_up));
                }
                send_inputs(&inputs)
            }
            InputEventType::FlagsChanged => {
                let actions = self
                    .modifiers
                    .flags_changed(event.key_code, event.modifiers);
                send_inputs(&modifier_inputs(&actions))
            }
            InputEventType::UnicodeChar => {
                let steps = build_windows_unicode_char_steps(
                    &mut self.pending_surrogate,
                    event.key_code,
                    self.modifiers.held_keys(),
                );
                send_inputs(&unicode_step_inputs(&steps))
            }
        }
    }
}

impl Drop for WindowsInputInjector {
    fn drop(&mut self) {
        // A session can end without a peer Reset, so release everything the
        // remote user was holding: modifiers, ordinary keys, and buttons.
        let mut inputs = modifier_inputs(&self.modifiers.release_all());
        for (vk, extended) in self.active_keys.drain() {
            inputs.push(key_input_with_extended(vk, extended, true));
        }
        let mut button_flags = MOUSE_EVENT_FLAGS(0);
        for button in self.active_buttons.drain() {
            button_flags |= match button {
                0 => MOUSEEVENTF_LEFTUP,
                1 => MOUSEEVENTF_RIGHTUP,
                _ => MOUSEEVENTF_MIDDLEUP,
            };
        }
        if button_flags != MOUSE_EVENT_FLAGS(0) {
            inputs.push(mouse_input(0, 0, 0, button_flags));
        }
        let _ = send_inputs(&inputs);
    }
}

fn unicode_step_inputs(steps: &[WindowsUnicodeStep]) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(steps.len());
    for &step in steps {
        match step {
            WindowsUnicodeStep::ModifierRelease(key_code) => {
                if let Some((vk, extended)) = macos_keycode_to_windows_key(key_code) {
                    inputs.push(key_input_with_extended(vk, extended, true));
                }
            }
            WindowsUnicodeStep::ModifierPress(key_code) => {
                if let Some((vk, extended)) = macos_keycode_to_windows_key(key_code) {
                    inputs.push(key_input_with_extended(vk, extended, false));
                }
            }
            WindowsUnicodeStep::UnicodeDown(code_unit) => {
                inputs.push(unicode_input(code_unit, false));
            }
            WindowsUnicodeStep::UnicodeUp(code_unit) => {
                inputs.push(unicode_input(code_unit, true));
            }
        }
    }
    inputs
}

fn current_virtual_desktop() -> io::Result<VirtualDesktop> {
    let x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(VirtualDesktop {
        x,
        y,
        width: width as u32,
        height: height as u32,
    })
}

/// Win32 key events for modifier transitions. Right-side keys keep their own
/// VK (Right Alt stays AltGr / the Korean Han/Eng key).
fn modifier_inputs(actions: &[KeyAction]) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(actions.len() * 2);
    for action in actions {
        let (key_code, phases): (u16, &[bool]) = match action {
            KeyAction::Press(key) => (*key, &[false]),
            KeyAction::Release(key) => (*key, &[true]),
            KeyAction::Tap(key) => (*key, &[false, true]),
        };
        if let Some((vk, extended)) = macos_keycode_to_windows_key(key_code) {
            for key_up in phases {
                inputs.push(key_input_with_extended(vk, extended, *key_up));
            }
        }
    }
    inputs
}

fn key_input(vk: u16, key_up: bool) -> INPUT {
    key_input_with_extended(vk, vk_is_extended(vk), key_up)
}

fn key_input_with_extended(vk: u16, extended: bool, key_up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn unicode_input(code_unit: u16, key_up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: code_unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_inputs(inputs: &[INPUT]) -> io::Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent == inputs.len() as u32 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
