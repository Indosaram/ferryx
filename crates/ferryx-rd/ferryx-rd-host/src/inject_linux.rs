//! Wayland-safe Linux input injection through `/dev/uinput`.
//!
//! The kernel sees the generated keyboard and absolute pointer as ordinary
//! input devices, so injection works under Hyprland without compositor-specific
//! virtual-input protocols.
//!
//! ## Permissions (Arch/Omarchy)
//!
//! Create a dedicated `uinput` group and grant it the device with udev:
//!
//! ```text
//! # /etc/udev/rules.d/70-mahord-uinput.rules
//! KERNEL=="uinput", GROUP="uinput", MODE="0660", OPTIONS+="static_node=uinput"
//! ```
//!
//! Then run `sudo groupadd -f uinput`, add the host user with
//! `sudo usermod -aG uinput $USER`, load `uinput`, reload udev rules, and log
//! out/in. The process must never run setuid or as root merely for injection.

use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    io,
    process::{Command, Stdio},
    sync::{
        mpsc::{sync_channel, SyncSender, TrySendError},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use evdev::{
    uinput::VirtualDevice, AbsInfo, AbsoluteAxisCode, AbsoluteAxisEvent, AttributeSet, EventType,
    InputEvent, KeyCode, RelativeAxisCode, UinputAbsSetup,
};
use ferryx_rd_proto::{InputEvent as WireInputEvent, InputEventType, Modifiers};

use crate::modifier_keys::{is_modifier_key, KeyAction, ModifierKeys};

/// Derives evdev absolute axis max limits for uinput setup.
///
/// Linux evdev absolute axes are inclusive `[minimum, maximum]`. For a desktop
/// of width `W` (pixels `0..W-1`), the maximum coordinate index is `W - 1`. Setting
/// `maximum = W` creates `W + 1` discrete values, causing compositors/libinput to
/// scale incoming coordinates by `(W - 1) / W` and introducing a systematic -1 pixel boundary error.
pub fn evdev_abs_axis_max(dimension: u32) -> i32 {
    dimension.saturating_sub(1) as i32
}

/// Target output position and dimensions in compositor/global logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Signed origin of the logical desktop. Outputs left of or above the
    /// primary display make this negative.
    pub desktop_x: i32,
    pub desktop_y: i32,
    pub desktop_width: u32,
    pub desktop_height: u32,
}

impl OutputGeometry {
    pub fn single_output(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
            desktop_x: 0,
            desktop_y: 0,
            desktop_width: width,
            desktop_height: height,
        }
    }
}

/// Pure coordinate mapping used by the uinput backend.
pub fn map_normalized_to_output(
    normalized_x: f32,
    normalized_y: f32,
    geometry: OutputGeometry,
) -> (u32, u32) {
    let x = normalized_x.clamp(0.0, 1.0) * geometry.width.saturating_sub(1) as f32;
    // Protocol convention inverts Y (1.0 - y) for legacy macOS compatibility.
    // Invert it back so (0,0) is top-left on Linux.
    let y = (1.0 - normalized_y).clamp(0.0, 1.0) * geometry.height.saturating_sub(1) as f32;
    // The uinput absolute axes are unsigned, so shift by the signed desktop
    // origin instead of clamping negative multi-monitor offsets to zero.
    (
        (i64::from(geometry.x) - i64::from(geometry.desktop_x) + x.round() as i64).max(0) as u32,
        (i64::from(geometry.y) - i64::from(geometry.desktop_y) + y.round() as i64).max(0) as u32,
    )
}

/// Maps the v3/macOS virtual-key convention to Linux evdev keys.
///
/// The wire key code intentionally remains the existing macOS key code so all
/// hosts interoperate with the current clients.
pub fn macos_keycode_to_evdev(key_code: u16) -> Option<KeyCode> {
    use ferryx_rd_proto::extended_keys::*;
    Some(match key_code {
        MEDIA_PLAY_PAUSE => KeyCode::KEY_PLAYPAUSE,
        MEDIA_NEXT => KeyCode::KEY_NEXTSONG,
        MEDIA_PREVIOUS => KeyCode::KEY_PREVIOUSSONG,
        MEDIA_STOP => KeyCode::KEY_STOPCD,
        BROWSER_BACK => KeyCode::KEY_BACK,
        BROWSER_FORWARD => KeyCode::KEY_FORWARD,
        BROWSER_REFRESH => KeyCode::KEY_REFRESH,
        BROWSER_STOP => KeyCode::KEY_STOP,
        BROWSER_SEARCH => KeyCode::KEY_SEARCH,
        BROWSER_FAVORITES => KeyCode::KEY_BOOKMARKS,
        BROWSER_HOME => KeyCode::KEY_HOMEPAGE,
        F21 => KeyCode::KEY_F21,
        F22 => KeyCode::KEY_F22,
        F23 => KeyCode::KEY_F23,
        F24 => KeyCode::KEY_F24,
        PRINT_SCREEN => KeyCode::KEY_SYSRQ,
        SCROLL_LOCK => KeyCode::KEY_SCROLLLOCK,
        PAUSE => KeyCode::KEY_PAUSE,
        HANGUL => KeyCode::KEY_HANGEUL,
        HANJA => KeyCode::KEY_HANJA,
        0 => KeyCode::KEY_A,
        1 => KeyCode::KEY_S,
        2 => KeyCode::KEY_D,
        3 => KeyCode::KEY_F,
        4 => KeyCode::KEY_H,
        5 => KeyCode::KEY_G,
        6 => KeyCode::KEY_Z,
        7 => KeyCode::KEY_X,
        8 => KeyCode::KEY_C,
        9 => KeyCode::KEY_V,
        10 => KeyCode::KEY_102ND,
        11 => KeyCode::KEY_B,
        12 => KeyCode::KEY_Q,
        13 => KeyCode::KEY_W,
        14 => KeyCode::KEY_E,
        15 => KeyCode::KEY_R,
        16 => KeyCode::KEY_Y,
        17 => KeyCode::KEY_T,
        18 => KeyCode::KEY_1,
        19 => KeyCode::KEY_2,
        20 => KeyCode::KEY_3,
        21 => KeyCode::KEY_4,
        22 => KeyCode::KEY_6,
        23 => KeyCode::KEY_5,
        24 => KeyCode::KEY_EQUAL,
        25 => KeyCode::KEY_9,
        26 => KeyCode::KEY_7,
        27 => KeyCode::KEY_MINUS,
        28 => KeyCode::KEY_8,
        29 => KeyCode::KEY_0,
        30 => KeyCode::KEY_RIGHTBRACE,
        31 => KeyCode::KEY_O,
        32 => KeyCode::KEY_U,
        33 => KeyCode::KEY_LEFTBRACE,
        34 => KeyCode::KEY_I,
        35 => KeyCode::KEY_P,
        36 => KeyCode::KEY_ENTER,
        37 => KeyCode::KEY_L,
        38 => KeyCode::KEY_J,
        39 => KeyCode::KEY_APOSTROPHE,
        40 => KeyCode::KEY_K,
        41 => KeyCode::KEY_SEMICOLON,
        42 => KeyCode::KEY_BACKSLASH,
        43 => KeyCode::KEY_COMMA,
        44 => KeyCode::KEY_SLASH,
        45 => KeyCode::KEY_N,
        46 => KeyCode::KEY_M,
        47 => KeyCode::KEY_DOT,
        48 => KeyCode::KEY_TAB,
        49 => KeyCode::KEY_SPACE,
        50 => KeyCode::KEY_GRAVE,
        51 => KeyCode::KEY_BACKSPACE,
        53 => KeyCode::KEY_ESC,
        54 => KeyCode::KEY_RIGHTMETA,
        55 => KeyCode::KEY_LEFTMETA,
        56 => KeyCode::KEY_LEFTSHIFT,
        57 => KeyCode::KEY_CAPSLOCK,
        58 => KeyCode::KEY_LEFTALT,
        59 => KeyCode::KEY_LEFTCTRL,
        60 => KeyCode::KEY_RIGHTSHIFT,
        61 => KeyCode::KEY_RIGHTALT,
        62 => KeyCode::KEY_RIGHTCTRL,
        63 => KeyCode::KEY_FN,
        64 => KeyCode::KEY_F17,
        65 => KeyCode::KEY_KPDOT,
        67 => KeyCode::KEY_KPASTERISK,
        69 => KeyCode::KEY_KPPLUS,
        71 => KeyCode::KEY_NUMLOCK,
        72 => KeyCode::KEY_VOLUMEUP,
        73 => KeyCode::KEY_VOLUMEDOWN,
        74 => KeyCode::KEY_MUTE,
        75 => KeyCode::KEY_KPSLASH,
        76 => KeyCode::KEY_KPENTER,
        78 => KeyCode::KEY_KPMINUS,
        79 => KeyCode::KEY_F18,
        80 => KeyCode::KEY_F19,
        81 => KeyCode::KEY_KPEQUAL,
        82 => KeyCode::KEY_KP0,
        83 => KeyCode::KEY_KP1,
        84 => KeyCode::KEY_KP2,
        85 => KeyCode::KEY_KP3,
        86 => KeyCode::KEY_KP4,
        87 => KeyCode::KEY_KP5,
        88 => KeyCode::KEY_KP6,
        89 => KeyCode::KEY_KP7,
        90 => KeyCode::KEY_F20,
        91 => KeyCode::KEY_KP8,
        92 => KeyCode::KEY_KP9,
        93 => KeyCode::KEY_YEN,
        94 => KeyCode::KEY_RO,
        95 => KeyCode::KEY_KPCOMMA,
        96 => KeyCode::KEY_F5,
        97 => KeyCode::KEY_F6,
        98 => KeyCode::KEY_F7,
        99 => KeyCode::KEY_F3,
        100 => KeyCode::KEY_F8,
        101 => KeyCode::KEY_F9,
        102 => KeyCode::KEY_MUHENKAN,
        103 => KeyCode::KEY_F11,
        104 => KeyCode::KEY_HENKAN,
        105 => KeyCode::KEY_F13,
        106 => KeyCode::KEY_F16,
        107 => KeyCode::KEY_F14,
        109 => KeyCode::KEY_F10,
        110 => KeyCode::KEY_COMPOSE,
        111 => KeyCode::KEY_F12,
        113 => KeyCode::KEY_F15,
        114 => KeyCode::KEY_INSERT,
        115 => KeyCode::KEY_HOME,
        116 => KeyCode::KEY_PAGEUP,
        117 => KeyCode::KEY_DELETE,
        118 => KeyCode::KEY_F4,
        119 => KeyCode::KEY_END,
        120 => KeyCode::KEY_F2,
        121 => KeyCode::KEY_PAGEDOWN,
        122 => KeyCode::KEY_F1,
        123 => KeyCode::KEY_LEFT,
        124 => KeyCode::KEY_RIGHT,
        125 => KeyCode::KEY_DOWN,
        126 => KeyCode::KEY_UP,
        _ => return None,
    })
}

/// Maps an ASCII character to an evdev KeyCode and whether Shift is required.
pub fn ascii_to_evdev(ch: char) -> Option<(KeyCode, bool)> {
    match ch {
        'a'..='z' => {
            let key = match ch {
                'a' => KeyCode::KEY_A,
                'b' => KeyCode::KEY_B,
                'c' => KeyCode::KEY_C,
                'd' => KeyCode::KEY_D,
                'e' => KeyCode::KEY_E,
                'f' => KeyCode::KEY_F,
                'g' => KeyCode::KEY_G,
                'h' => KeyCode::KEY_H,
                'i' => KeyCode::KEY_I,
                'j' => KeyCode::KEY_J,
                'k' => KeyCode::KEY_K,
                'l' => KeyCode::KEY_L,
                'm' => KeyCode::KEY_M,
                'n' => KeyCode::KEY_N,
                'o' => KeyCode::KEY_O,
                'p' => KeyCode::KEY_P,
                'q' => KeyCode::KEY_Q,
                'r' => KeyCode::KEY_R,
                's' => KeyCode::KEY_S,
                't' => KeyCode::KEY_T,
                'u' => KeyCode::KEY_U,
                'v' => KeyCode::KEY_V,
                'w' => KeyCode::KEY_W,
                'x' => KeyCode::KEY_X,
                'y' => KeyCode::KEY_Y,
                'z' => KeyCode::KEY_Z,
                _ => unreachable!(),
            };
            Some((key, false))
        }
        'A'..='Z' => {
            let lower = ch.to_ascii_lowercase();
            ascii_to_evdev(lower).map(|(k, _)| (k, true))
        }
        '0'..='9' => {
            let key = match ch {
                '0' => KeyCode::KEY_0,
                '1' => KeyCode::KEY_1,
                '2' => KeyCode::KEY_2,
                '3' => KeyCode::KEY_3,
                '4' => KeyCode::KEY_4,
                '5' => KeyCode::KEY_5,
                '6' => KeyCode::KEY_6,
                '7' => KeyCode::KEY_7,
                '8' => KeyCode::KEY_8,
                '9' => KeyCode::KEY_9,
                _ => unreachable!(),
            };
            Some((key, false))
        }
        ' ' => Some((KeyCode::KEY_SPACE, false)),
        '\n' | '\r' => Some((KeyCode::KEY_ENTER, false)),
        '\t' => Some((KeyCode::KEY_TAB, false)),
        '-' => Some((KeyCode::KEY_MINUS, false)),
        '_' => Some((KeyCode::KEY_MINUS, true)),
        '=' => Some((KeyCode::KEY_EQUAL, false)),
        '+' => Some((KeyCode::KEY_EQUAL, true)),
        '[' => Some((KeyCode::KEY_LEFTBRACE, false)),
        '{' => Some((KeyCode::KEY_LEFTBRACE, true)),
        ']' => Some((KeyCode::KEY_RIGHTBRACE, false)),
        '}' => Some((KeyCode::KEY_RIGHTBRACE, true)),
        ';' => Some((KeyCode::KEY_SEMICOLON, false)),
        ':' => Some((KeyCode::KEY_SEMICOLON, true)),
        '\'' => Some((KeyCode::KEY_APOSTROPHE, false)),
        '"' => Some((KeyCode::KEY_APOSTROPHE, true)),
        '`' => Some((KeyCode::KEY_GRAVE, false)),
        '~' => Some((KeyCode::KEY_GRAVE, true)),
        '\\' => Some((KeyCode::KEY_BACKSLASH, false)),
        '|' => Some((KeyCode::KEY_BACKSLASH, true)),
        ',' => Some((KeyCode::KEY_COMMA, false)),
        '<' => Some((KeyCode::KEY_COMMA, true)),
        '.' => Some((KeyCode::KEY_DOT, false)),
        '>' => Some((KeyCode::KEY_DOT, true)),
        '/' => Some((KeyCode::KEY_SLASH, false)),
        '?' => Some((KeyCode::KEY_SLASH, true)),
        '!' => Some((KeyCode::KEY_1, true)),
        '@' => Some((KeyCode::KEY_2, true)),
        '#' => Some((KeyCode::KEY_3, true)),
        '$' => Some((KeyCode::KEY_4, true)),
        '%' => Some((KeyCode::KEY_5, true)),
        '^' => Some((KeyCode::KEY_6, true)),
        '&' => Some((KeyCode::KEY_7, true)),
        '*' => Some((KeyCode::KEY_8, true)),
        '(' => Some((KeyCode::KEY_9, true)),
        ')' => Some((KeyCode::KEY_0, true)),
        _ => None,
    }
}

/// evdev key reports for modifier transitions, one report per entry. A Caps
/// Lock tap needs its press and release in separate reports to register.
pub(crate) fn modifier_reports(actions: &[KeyAction]) -> Vec<Vec<InputEvent>> {
    let mut reports = vec![Vec::new()];
    for action in actions {
        let (key_code, values): (u16, &[i32]) = match action {
            KeyAction::Press(key) => (*key, &[1]),
            KeyAction::Release(key) => (*key, &[0]),
            KeyAction::Tap(key) => (*key, &[1, 0]),
        };
        let Some(key) = macos_keycode_to_evdev(key_code) else {
            continue;
        };
        for (index, value) in values.iter().enumerate() {
            if index > 0 {
                reports.push(Vec::new());
            }
            if let Some(report) = reports.last_mut() {
                report.push(InputEvent::new(EventType::KEY.0, key.code(), *value));
            }
        }
    }
    reports.retain(|report| !report.is_empty());
    reports
}

pub enum LinuxInputInjector {
    Uinput(UinputInputInjector),
    X11(crate::capture_linux_x11::X11InputInjector),
}

impl LinuxInputInjector {
    pub fn new(geometry: OutputGeometry) -> io::Result<Self> {
        match UinputInputInjector::new(geometry) {
            Ok(uinput) => Ok(Self::Uinput(uinput)),
            Err(uinput_err) => match crate::capture_linux_x11::X11InputInjector::new(geometry) {
                Ok(x11) => {
                    tracing::warn!(%uinput_err, "uinput unavailable; using X11 XTest input fallback");
                    Ok(Self::X11(x11))
                }
                Err(x11_err) => Err(io::Error::new(
                    uinput_err.kind(),
                    format!("uinput: {uinput_err}; X11 XTest: {x11_err}"),
                )),
            },
        }
    }

    pub fn update_geometry(&mut self, geometry: OutputGeometry) -> io::Result<()> {
        match self {
            Self::Uinput(u) => u.update_geometry(geometry),
            Self::X11(x) => {
                x.update_geometry(geometry);
                Ok(())
            }
        }
    }

    pub fn flush_idle_text(&mut self, now: Instant) {
        match self {
            Self::Uinput(u) => u.flush_idle_text(now),
            Self::X11(x) => x.flush_idle_text(now),
        }
    }

    pub fn inject(&mut self, event: &WireInputEvent) -> io::Result<()> {
        match self {
            Self::Uinput(u) => u.inject(event),
            Self::X11(x) => x.inject(event),
        }
    }

    pub fn inject_unicode_text(&mut self, text: &str) -> io::Result<()> {
        match self {
            Self::Uinput(u) => u.inject_unicode_text(text),
            Self::X11(x) => x.inject_unicode_text(text),
        }
    }
}

fn virtual_wheel_keys() -> AttributeSet<KeyCode> {
    AttributeSet::from_iter([KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE])
}

pub struct UinputInputInjector {
    gamepads: crate::gamepad_linux::Gamepads,
    pointer: VirtualDevice,
    wheel: VirtualDevice,
    keyboard: VirtualDevice,
    geometry: OutputGeometry,
    modifiers: ModifierKeys,
    held_keys: HashSet<KeyCode>,
    pending_surrogate: Option<u16>,
    unicode_worker: UnicodeWorker,
    unicode_batch: UnicodeBatch,
    vertical_wheel: WheelAccumulator,
    horizontal_wheel: WheelAccumulator,
}

impl UinputInputInjector {
    pub fn new(geometry: OutputGeometry) -> io::Result<Self> {
        if geometry.width == 0
            || geometry.height == 0
            || geometry.desktop_width == 0
            || geometry.desktop_height == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "output and desktop dimensions must be non-zero",
            ));
        }

        let pointer_keys =
            AttributeSet::from_iter([KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE]);
        let props = AttributeSet::from_iter([evdev::PropType::DIRECT]);
        let max_x = evdev_abs_axis_max(geometry.desktop_width);
        let max_y = evdev_abs_axis_max(geometry.desktop_height);
        let abs_info_x = AbsInfo::new(-1, 0, max_x, 0, 0, 28);
        let abs_info_y = AbsInfo::new(-1, 0, max_y, 0, 0, 28);
        let abs_x = UinputAbsSetup::new(AbsoluteAxisCode::ABS_X, abs_info_x);
        let abs_y = UinputAbsSetup::new(AbsoluteAxisCode::ABS_Y, abs_info_y);
        let pointer = VirtualDevice::builder()?
            .name("MahoRD Virtual Pointer")
            .with_properties(&props)?
            .with_keys(&pointer_keys)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .build()?;

        let wheel_keys = virtual_wheel_keys();
        let relative_axes = AttributeSet::from_iter([
            RelativeAxisCode::REL_WHEEL,
            RelativeAxisCode::REL_HWHEEL,
            RelativeAxisCode::REL_WHEEL_HI_RES,
            RelativeAxisCode::REL_HWHEEL_HI_RES,
            RelativeAxisCode::REL_X,
            RelativeAxisCode::REL_Y,
        ]);
        let wheel = VirtualDevice::builder()?
            .name("MahoRD Virtual Wheel")
            .with_keys(&wheel_keys)?
            .with_relative_axes(&relative_axes)?
            .build()?;

        let mut keyboard_keys = AttributeSet::<KeyCode>::new();
        for code in (0..=126).chain(0x100..=ferryx_rd_proto::extended_keys::LAST) {
            if let Some(key) = macos_keycode_to_evdev(code) {
                keyboard_keys.insert(key);
            }
        }
        for key in [
            KeyCode::KEY_LEFTSHIFT,
            KeyCode::KEY_LEFTCTRL,
            KeyCode::KEY_LEFTALT,
            KeyCode::KEY_LEFTMETA,
            KeyCode::KEY_CAPSLOCK,
        ] {
            keyboard_keys.insert(key);
        }
        let keyboard = VirtualDevice::builder()?
            .name("MahoRD Virtual Keyboard")
            .with_keys(&keyboard_keys)?
            .build()?;

        Ok(Self {
            gamepads: crate::gamepad_linux::Gamepads::default(),
            pointer,
            wheel,
            keyboard,
            geometry,
            modifiers: ModifierKeys::default(),
            held_keys: HashSet::new(),
            pending_surrogate: None,
            unicode_worker: UnicodeWorker::spawn(inject_session_unicode),
            unicode_batch: UnicodeBatch::default(),
            vertical_wheel: WheelAccumulator::default(),
            horizontal_wheel: WheelAccumulator::default(),
        })
    }

    pub fn update_geometry(&mut self, geometry: OutputGeometry) -> io::Result<()> {
        if self.geometry.desktop_width != geometry.desktop_width
            || self.geometry.desktop_height != geometry.desktop_height
        {
            *self = Self::new(geometry)?;
            return Ok(());
        }
        self.geometry = geometry;
        Ok(())
    }

    /// Flush coalesced non-ASCII text once no more arrived for
    /// `UNICODE_BATCH_IDLE`. The session loop calls this on every iteration.
    pub fn flush_idle_text(&mut self, now: Instant) {
        if let Some(text) = self.unicode_batch.take_if_idle(now) {
            self.type_unicode(&text);
        }
    }

    fn emit_modifiers(&mut self, actions: &[KeyAction]) -> io::Result<()> {
        for report in modifier_reports(actions) {
            self.keyboard.emit(&report)?;
        }
        Ok(())
    }

    fn flush_pending_text(&mut self) {
        if let Some(text) = self.unicode_batch.take_pending() {
            self.type_unicode(&text);
        }
    }

    /// Hands text to the ordered `wtype` worker; never blocks the input thread.
    fn type_unicode(&mut self, text: &str) {
        self.unicode_worker.submit(text.to_owned());
    }

    fn inject_ctrl_v(&mut self) -> io::Result<()> {
        let held_mods: Vec<u16> = self.modifiers.held_keys().to_vec();
        if !held_mods.is_empty() {
            let releases: Vec<KeyAction> =
                held_mods.iter().copied().map(KeyAction::Release).collect();
            self.emit_modifiers(&releases)?;
        }
        let result = (|| -> io::Result<()> {
            self.keyboard.emit(&[InputEvent::new(
                EventType::KEY.0,
                KeyCode::KEY_LEFTCTRL.code(),
                1,
            )])?;
            self.keyboard
                .emit(&[InputEvent::new(EventType::KEY.0, KeyCode::KEY_V.code(), 1)])?;
            self.keyboard
                .emit(&[InputEvent::new(EventType::KEY.0, KeyCode::KEY_V.code(), 0)])?;
            self.keyboard.emit(&[InputEvent::new(
                EventType::KEY.0,
                KeyCode::KEY_LEFTCTRL.code(),
                0,
            )])?;
            Ok(())
        })();
        if !held_mods.is_empty() {
            let presses: Vec<KeyAction> = held_mods.into_iter().map(KeyAction::Press).collect();
            let _ = self.emit_modifiers(&presses);
        }
        result
    }

    /// Injects bulk UTF-8 Unicode text through a single consistent text-typing
    /// backend without splitting mixed ASCII + non-ASCII strings across uinput.
    /// Falls back to clipboard-save -> write -> Ctrl+V -> restore when `wtype`
    /// or `xdotool` is unavailable or unsupported by the compositor.
    pub fn inject_unicode_text(&mut self, text: &str) -> io::Result<()> {
        self.flush_pending_text();
        self.unicode_worker.wait_idle();
        self.pending_surrogate = None;
        let backend = select_unicode_backend(
            env::var_os("WAYLAND_DISPLAY").as_deref(),
            env::var_os("DISPLAY").as_deref(),
        );
        inject_unicode_text_with(
            text,
            |whole| match backend {
                Some(LinuxUnicodeBackend::WaylandWtype) => inject_wayland_unicode(whole),
                Some(LinuxUnicodeBackend::X11Xdotool) => {
                    inject_x11_unicode_for_display(None, whole)
                }
                None => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no WAYLAND_DISPLAY or DISPLAY set for Linux Unicode input",
                )),
            },
            |whole| {
                let clip_backend = match backend {
                    Some(LinuxUnicodeBackend::WaylandWtype) => {
                        crate::clipboard_linux::ClipboardBackend::Wayland
                    }
                    Some(LinuxUnicodeBackend::X11Xdotool) => {
                        crate::clipboard_linux::ClipboardBackend::X11
                    }
                    None => {
                        crate::clipboard_linux::ClipboardBackend::detect().map_err(|error| {
                            io::Error::new(io::ErrorKind::NotFound, error.to_string())
                        })?
                    }
                };
                clipboard_paste_fallback(clip_backend, None, whole, || self.inject_ctrl_v())
            },
        )
    }

    pub fn inject(&mut self, event: &WireInputEvent) -> io::Result<()> {
        if !event.x.is_finite()
            || !event.y.is_finite()
            || !event.scroll_dx.is_finite()
            || !event.scroll_dy.is_finite()
        {
            return Ok(());
        }
        // Text queued before any key, pointer, or Reset event must land first.
        if flushes_pending_text(event.event_type) {
            self.flush_pending_text();
        }
        // `wtype` runs on a worker; uinput keyboard events must still land
        // after text queued before them. Pointer, wheel, and gamepad events
        // are independent devices and never wait.
        if matches!(
            event.event_type,
            InputEventType::KeyDown
                | InputEventType::KeyUp
                | InputEventType::FlagsChanged
                | InputEventType::Reset
        ) {
            self.unicode_worker.wait_idle();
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
                let (pixel_x, pixel_y) = map_normalized_to_output(event.x, event.y, self.geometry);
                // Fixed-size batch: pointer moves are the hottest input path.
                let mut events = [
                    *AbsoluteAxisEvent::new(AbsoluteAxisCode::ABS_X, pixel_x as i32),
                    *AbsoluteAxisEvent::new(AbsoluteAxisCode::ABS_Y, pixel_y as i32),
                    InputEvent::new(EventType::SYNCHRONIZATION.0, 0, 0),
                ];
                let mut len = 2;
                let button = match event.event_type {
                    InputEventType::LeftMouseDown | InputEventType::PenDown => {
                        Some((KeyCode::BTN_LEFT, 1))
                    }
                    InputEventType::LeftMouseUp | InputEventType::PenUp => {
                        Some((KeyCode::BTN_LEFT, 0))
                    }
                    InputEventType::RightMouseDown => Some((KeyCode::BTN_RIGHT, 1)),
                    InputEventType::RightMouseUp => Some((KeyCode::BTN_RIGHT, 0)),
                    InputEventType::MiddleMouseDown => Some((KeyCode::BTN_MIDDLE, 1)),
                    InputEventType::MiddleMouseUp => Some((KeyCode::BTN_MIDDLE, 0)),
                    _ => None,
                };
                if let Some((key, value)) = button {
                    events[len] = InputEvent::new(EventType::KEY.0, key.code(), value);
                    len += 1;
                }
                self.pointer.emit(&events[..len])
            }
            InputEventType::GamepadAxis
            | InputEventType::GamepadButtonDown
            | InputEventType::GamepadButtonUp => self.gamepads.inject(event),
            InputEventType::RelativeMove => {
                let dx = event.scroll_dx.round() as i32;
                let dy = event.scroll_dy.round() as i32;
                let mut events = Vec::with_capacity(2);
                if dx != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_X.0,
                        dx,
                    ));
                }
                if dy != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_Y.0,
                        dy,
                    ));
                }
                if events.is_empty() {
                    Ok(())
                } else {
                    self.wheel.emit(&events)
                }
            }
            InputEventType::Reset => {
                self.gamepads.reset();
                let pointer_events = vec![
                    InputEvent::new(EventType::KEY.0, KeyCode::BTN_LEFT.code(), 0),
                    InputEvent::new(EventType::KEY.0, KeyCode::BTN_RIGHT.code(), 0),
                    InputEvent::new(EventType::KEY.0, KeyCode::BTN_MIDDLE.code(), 0),
                ];
                let _ = self.pointer.emit(&pointer_events);
                let mut kb_events = Vec::new();
                for key in self.held_keys.drain() {
                    kb_events.push(InputEvent::new(EventType::KEY.0, key.code(), 0));
                }
                for key in [
                    KeyCode::KEY_LEFTSHIFT,
                    KeyCode::KEY_RIGHTSHIFT,
                    KeyCode::KEY_LEFTCTRL,
                    KeyCode::KEY_RIGHTCTRL,
                    KeyCode::KEY_LEFTALT,
                    KeyCode::KEY_RIGHTALT,
                    KeyCode::KEY_LEFTMETA,
                    KeyCode::KEY_RIGHTMETA,
                    KeyCode::KEY_CAPSLOCK,
                ] {
                    kb_events.push(InputEvent::new(EventType::KEY.0, key.code(), 0));
                }
                self.modifiers.release_all();
                self.pending_surrogate = None;
                self.vertical_wheel = WheelAccumulator::default();
                self.horizontal_wheel = WheelAccumulator::default();
                if !kb_events.is_empty() {
                    let _ = self.keyboard.emit(&kb_events);
                }
                Ok(())
            }
            InputEventType::ScrollWheel => {
                let discrete = event.is_discrete_wheel();
                let (vertical, vertical_notches) = self
                    .vertical_wheel
                    .convert_for_unit(-event.scroll_dy, discrete);
                let (horizontal, horizontal_notches) = self
                    .horizontal_wheel
                    .convert_for_unit(event.scroll_dx, discrete);
                let mut events = Vec::with_capacity(4);
                if vertical_notches != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_WHEEL.0,
                        vertical_notches,
                    ));
                }
                if vertical != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_WHEEL_HI_RES.0,
                        vertical,
                    ));
                }
                if horizontal_notches != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_HWHEEL.0,
                        horizontal_notches,
                    ));
                }
                if horizontal != 0 {
                    events.push(InputEvent::new(
                        EventType::RELATIVE.0,
                        RelativeAxisCode::REL_HWHEEL_HI_RES.0,
                        horizontal,
                    ));
                }
                if events.is_empty() {
                    Ok(())
                } else {
                    self.wheel.emit(&events)
                }
            }
            InputEventType::KeyDown | InputEventType::KeyUp => {
                let is_down = event.event_type == InputEventType::KeyDown;
                if is_modifier_key(event.key_code) {
                    let actions = self.modifiers.key_changed(event.key_code, is_down);
                    return self.emit_modifiers(&actions);
                }
                if let Some(key) = macos_keycode_to_evdev(event.key_code) {
                    let actions = self.modifiers.sync(event.modifiers);
                    self.emit_modifiers(&actions)?;
                    self.keyboard.emit(&[InputEvent::new(
                        EventType::KEY.0,
                        key.code(),
                        i32::from(is_down),
                    )])?;
                    if is_down {
                        self.held_keys.insert(key);
                    } else {
                        self.held_keys.remove(&key);
                    }
                }
                Ok(())
            }
            InputEventType::FlagsChanged => {
                let actions = self
                    .modifiers
                    .flags_changed(event.key_code, event.modifiers);
                self.emit_modifiers(&actions)
            }
            InputEventType::UnicodeChar => {
                if let Some(ch) = decode_utf16_unit(&mut self.pending_surrogate, event.key_code)? {
                    if ch == '\0' {
                        return Ok(());
                    }
                    match text_input_route(ch) {
                        TextInputRoute::Evdev(key, needs_shift) => {
                            self.flush_pending_text();
                            self.unicode_worker.wait_idle();
                            // Separate SYN reports preserve each key transition.
                            if needs_shift {
                                self.keyboard.emit(&[InputEvent::new(
                                    EventType::KEY.0,
                                    KeyCode::KEY_LEFTSHIFT.code(),
                                    1,
                                )])?;
                            }
                            self.keyboard.emit(&[InputEvent::new(
                                EventType::KEY.0,
                                key.code(),
                                1,
                            )])?;
                            self.keyboard.emit(&[InputEvent::new(
                                EventType::KEY.0,
                                key.code(),
                                0,
                            )])?;
                            if needs_shift {
                                self.keyboard.emit(&[InputEvent::new(
                                    EventType::KEY.0,
                                    KeyCode::KEY_LEFTSHIFT.code(),
                                    0,
                                )])?;
                            }
                        }
                        TextInputRoute::Unicode => {
                            if let Some(text) = self.unicode_batch.push(ch, Instant::now()) {
                                self.type_unicode(&text);
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TextInputRoute {
    Evdev(KeyCode, bool),
    Unicode,
}

pub(crate) fn text_input_route(ch: char) -> TextInputRoute {
    match ascii_to_evdev(ch) {
        Some((key, shift)) => TextInputRoute::Evdev(key, shift),
        None => TextInputRoute::Unicode,
    }
}

/// Idle gap after which queued non-ASCII text is typed.
const UNICODE_BATCH_IDLE: Duration = Duration::from_millis(8);
/// Upper bound per subprocess invocation so one spawn stays inside its timeout.
const UNICODE_BATCH_MAX_CHARS: usize = 32;

/// Every event except `UnicodeChar` flushes queued text first; ASCII
/// `UnicodeChar` flushes on its own route before reaching key injection.
pub(crate) fn flushes_pending_text(event_type: InputEventType) -> bool {
    event_type != InputEventType::UnicodeChar
}

/// Coalesces consecutive non-ASCII characters into one Unicode helper invocation.
#[derive(Default)]
pub(crate) struct UnicodeBatch {
    text: String,
    chars: usize,
    last: Option<Instant>,
}

impl UnicodeBatch {
    /// Queue `ch`; returns the batch when it reached its size cap.
    pub(crate) fn push(&mut self, ch: char, now: Instant) -> Option<String> {
        self.text.push(ch);
        self.chars += 1;
        self.last = Some(now);
        (self.chars >= UNICODE_BATCH_MAX_CHARS).then(|| self.take())
    }

    pub(crate) fn take_if_idle(&mut self, now: Instant) -> Option<String> {
        let last = self.last?;
        (now.saturating_duration_since(last) >= UNICODE_BATCH_IDLE).then(|| self.take())
    }

    pub(crate) fn take_pending(&mut self) -> Option<String> {
        (!self.text.is_empty()).then(|| self.take())
    }

    fn take(&mut self) -> String {
        self.chars = 0;
        self.last = None;
        std::mem::take(&mut self.text)
    }
}

/// Queue depth for text waiting on the Unicode helper; beyond it text is dropped
/// so a wedged display server cannot grow memory without bound.
const UNICODE_QUEUE_DEPTH: usize = 64;

/// Runs blocking Unicode insertions on one FIFO thread so batches keep their
/// order while the input loop stays free.
pub(crate) struct UnicodeWorker {
    sender: Option<SyncSender<String>>,
    in_flight: Arc<(Mutex<usize>, Condvar)>,
    warned: bool,
    handle: Option<thread::JoinHandle<()>>,
}

impl UnicodeWorker {
    pub(crate) fn spawn<F>(backend: F) -> Self
    where
        F: Fn(&str) -> io::Result<()> + Send + 'static,
    {
        let (sender, receiver) = sync_channel::<String>(UNICODE_QUEUE_DEPTH);
        let in_flight = Arc::new((Mutex::new(0_usize), Condvar::new()));
        let worker_state = Arc::clone(&in_flight);
        let handle = thread::Builder::new()
            .name("maho-unicode-input".into())
            .spawn(move || {
                let mut warned = false;
                while let Ok(text) = receiver.recv() {
                    if let Err(error) = backend(&text) {
                        if !warned {
                            tracing::warn!(%error, "Linux Unicode input backend unavailable; dropping text");
                            warned = true;
                        }
                    }
                    let (count, idle) = &*worker_state;
                    let mut count = count.lock().unwrap_or_else(|e| e.into_inner());
                    *count -= 1;
                    if *count == 0 {
                        idle.notify_all();
                    }
                }
            })
            .ok();
        Self {
            sender: handle.as_ref().and(Some(sender)),
            in_flight,
            warned: false,
            handle,
        }
    }

    pub(crate) fn submit(&mut self, text: String) {
        let Some(sender) = &self.sender else {
            self.warn_once("Unicode worker unavailable; dropping text");
            return;
        };
        let (count, _) = &*self.in_flight;
        *count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        match sender.try_send(text) {
            Ok(()) => {}
            Err(error) => {
                let (count, idle) = &*self.in_flight;
                let mut count = count.lock().unwrap_or_else(|e| e.into_inner());
                *count -= 1;
                if *count == 0 {
                    idle.notify_all();
                }
                drop(count);
                self.warn_once(match error {
                    TrySendError::Full(_) => "Unicode input queue full; dropping text",
                    TrySendError::Disconnected(_) => "Unicode worker stopped; dropping text",
                });
            }
        }
    }

    fn warn_once(&mut self, message: &str) {
        if !self.warned {
            tracing::warn!("{message}");
            self.warned = true;
        }
    }

    /// Blocks until every queued insertion finished.
    pub(crate) fn wait_idle(&self) {
        let (count, idle) = &*self.in_flight;
        let mut count = count.lock().unwrap_or_else(|e| e.into_inner());
        while *count > 0 {
            count = idle.wait(count).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for UnicodeWorker {
    fn drop(&mut self) {
        self.sender = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// External helper selected for non-ASCII Unicode input on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinuxUnicodeBackend {
    WaylandWtype,
    X11Xdotool,
}

fn has_non_blank_os_str(value: &OsStr) -> bool {
    value
        .to_str()
        .map_or(!value.is_empty(), |text| !text.trim().is_empty())
}

/// Selects the Linux Unicode helper from display environment variables,
/// preferring Wayland over X11 when both are set and non-blank.
pub(crate) fn select_unicode_backend(
    wayland_display: Option<&OsStr>,
    x11_display: Option<&OsStr>,
) -> Option<LinuxUnicodeBackend> {
    if wayland_display.is_some_and(has_non_blank_os_str) {
        Some(LinuxUnicodeBackend::WaylandWtype)
    } else if x11_display.is_some_and(has_non_blank_os_str) {
        Some(LinuxUnicodeBackend::X11Xdotool)
    } else {
        None
    }
}

const WAYLAND_UNICODE_TIMEOUT: Duration = Duration::from_millis(500);
const X11_UNICODE_BASE_TIMEOUT: Duration = Duration::from_millis(500);
const CLIPBOARD_PASTE_SETTLE: Duration = Duration::from_millis(80);

fn xdotool_type_args(text: &str) -> [&str; 6] {
    ["type", "--clearmodifiers", "--delay", "12", "--", text]
}

fn x11_unicode_timeout(text: &str) -> Duration {
    X11_UNICODE_BASE_TIMEOUT
        + Duration::from_millis((text.chars().count() as u64).saturating_mul(20))
            .min(Duration::from_secs(5))
}

fn run_unicode_command(
    program: &str,
    args: &[&str],
    env_vars: &[&str],
    env_overrides: &[(&str, &OsStr)],
    timeout: Duration,
) -> io::Result<()> {
    // Consecutive non-ASCII characters are coalesced by `UnicodeBatch`, so an
    // IME burst costs one spawn, not one per character. Kill and reap on
    // timeout or wait failure; ASCII never starts a subprocess.
    let deadline = Instant::now() + timeout;
    let mut command = Command::new(program);
    command
        .env("LC_ALL", "C.UTF-8")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for name in env_vars {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    for (name, value) in env_overrides {
        command.env(name, value);
    }
    let mut child = command.spawn().map_err(|error| {
        io::Error::new(error.kind(), format!("{program} spawn failed: {error}"))
    })?;
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!("{program} failed: {status}")))
                };
            }
            Ok(None) => {}
            Err(error) => {
                break Err(io::Error::new(
                    error.kind(),
                    format!("{program} wait failed: {error}"),
                ));
            }
        }
        if Instant::now() >= deadline {
            break Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{program} exceeded {} ms", timeout.as_millis()),
            ));
        }
        thread::sleep(Duration::from_millis(1));
    };
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn inject_wayland_unicode(text: &str) -> io::Result<()> {
    run_unicode_command(
        "wtype",
        &["--", text],
        &["WAYLAND_DISPLAY", "XDG_RUNTIME_DIR"],
        &[],
        WAYLAND_UNICODE_TIMEOUT,
    )
}

pub(crate) fn inject_x11_unicode_for_display(
    display: Option<&OsStr>,
    text: &str,
) -> io::Result<()> {
    let overrides: Vec<(&str, &OsStr)> = display
        .filter(|value| has_non_blank_os_str(value))
        .map(|value| ("DISPLAY", value))
        .into_iter()
        .collect();
    let args = xdotool_type_args(text);
    run_unicode_command(
        "xdotool",
        &args,
        &["DISPLAY", "XAUTHORITY"],
        &overrides,
        x11_unicode_timeout(text),
    )
}

/// Dispatches bulk UTF-8 text whole to `primary`, falling back cleanly to
/// `paste_fallback` on failure without splitting ASCII from non-ASCII.
pub(crate) fn inject_unicode_text_with<FPrimary, FPaste>(
    text: &str,
    primary: FPrimary,
    paste_fallback: FPaste,
) -> io::Result<()>
where
    FPrimary: FnOnce(&str) -> io::Result<()>,
    FPaste: FnOnce(&str) -> io::Result<()>,
{
    let sanitized: std::borrow::Cow<'_, str> = if text.contains('\0') {
        std::borrow::Cow::Owned(text.replace('\0', ""))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    if sanitized.is_empty() {
        return Ok(());
    }
    match primary(&sanitized) {
        Ok(()) => Ok(()),
        Err(primary_err) => {
            tracing::debug!(
                %primary_err,
                "primary Linux Unicode text backend failed; trying clipboard paste fallback"
            );
            paste_fallback(&sanitized).map_err(|fallback_err| {
                io::Error::new(
                    fallback_err.kind(),
                    format!(
                        "Unicode text injection failed (primary: {primary_err}; clipboard fallback: {fallback_err})"
                    ),
                )
            })
        }
    }
}

/// Saves current clipboard text (if any), writes `text`, triggers `send_ctrl_v`,
/// waits briefly for the focused client to read the selection, and restores the
/// previous clipboard value.
pub(crate) fn clipboard_paste_fallback(
    backend: crate::clipboard_linux::ClipboardBackend,
    x11_display: Option<&OsStr>,
    text: &str,
    mut send_ctrl_v: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let saved = crate::clipboard_linux::read_text_once(backend, x11_display)
        .ok()
        .flatten();
    crate::clipboard_linux::write_text_once(backend, x11_display, text)
        .map_err(|error| io::Error::other(error.to_string()))?;
    let paste_result = send_ctrl_v();
    thread::sleep(CLIPBOARD_PASTE_SETTLE);
    if let Some(previous) = saved {
        let _ = crate::clipboard_linux::write_text_once(backend, x11_display, &previous);
    }
    paste_result
}

fn inject_session_unicode(text: &str) -> io::Result<()> {
    match select_unicode_backend(
        env::var_os("WAYLAND_DISPLAY").as_deref(),
        env::var_os("DISPLAY").as_deref(),
    ) {
        Some(LinuxUnicodeBackend::WaylandWtype) => inject_wayland_unicode(text),
        Some(LinuxUnicodeBackend::X11Xdotool) => inject_x11_unicode_for_display(None, text),
        None => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no WAYLAND_DISPLAY or DISPLAY set for Linux Unicode input",
        )),
    }
}

/// Decode the wire's UTF-16 units without losing supplementary characters.
pub(crate) fn decode_utf16_unit(pending: &mut Option<u16>, unit: u16) -> io::Result<Option<char>> {
    if (0xD800..=0xDBFF).contains(&unit) {
        *pending = Some(unit);
        return Ok(None);
    }
    let scalar = if (0xDC00..=0xDFFF).contains(&unit) {
        let high = pending.take().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "unpaired UTF-16 low surrogate")
        })?;
        0x10000 + ((u32::from(high) - 0xD800) << 10) + u32::from(unit) - 0xDC00
    } else {
        *pending = None;
        u32::from(unit)
    };
    char::from_u32(scalar)
        .map(Some)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Unicode scalar"))
}

/// Accumulates browser pixels into integer high-resolution units and notches.
#[derive(Default)]
struct WheelAccumulator {
    fractional_units: f64,
    notch_units: i32,
}

impl WheelAccumulator {
    fn convert(&mut self, pixels: f32) -> (i32, i32) {
        if !pixels.is_finite() {
            return (0, 0);
        }
        let units = (f64::from(pixels) * 1.2 + self.fractional_units).clamp(-32767.0, 32767.0);
        let high_res = units.trunc() as i32;
        self.fractional_units = units - f64::from(high_res);
        self.notch_units += high_res;
        let notches = self.notch_units / 120;
        self.notch_units %= 120;
        (high_res, notches)
    }

    fn convert_for_unit(&mut self, pixels: f32, discrete: bool) -> (i32, i32) {
        if !discrete {
            return self.convert(pixels);
        }
        if !pixels.is_finite() || pixels == 0.0 {
            return (0, 0);
        }
        let notches = (pixels / 100.0).round() as i32;
        let notches = if notches == 0 {
            pixels.signum() as i32
        } else {
            notches
        };
        let max_notches = 32767 / 120;
        let notches = notches.clamp(-max_notches, max_notches);
        (notches * 120, notches)
    }
}

impl Drop for LinuxInputInjector {
    fn drop(&mut self) {
        let reset = WireInputEvent {
            event_type: InputEventType::Reset,
            x: 0.0,
            y: 0.0,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let _ = self.inject(&reset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regression_evdev_abs_axis_max_matches_pixel_index_boundary() {
        assert_eq!(evdev_abs_axis_max(6400), 6399);
        assert_eq!(evdev_abs_axis_max(1600), 1599);
        assert_eq!(evdev_abs_axis_max(3840), 3839);
        assert_eq!(evdev_abs_axis_max(1), 0);
        assert_eq!(evdev_abs_axis_max(0), 0);
    }

    #[test]
    fn maps_normalized_coordinates_into_target_output() {
        let geometry = OutputGeometry {
            x: 1920,
            y: 100,
            width: 2560,
            height: 1440,
            desktop_x: 0,
            desktop_y: 0,
            desktop_width: 4480,
            desktop_height: 1540,
        };
        for ((local_x, local_y), expected) in [
            ((0.0, 0.0), (1920, 100)),
            ((2560.0, 1440.0), (4479, 1539)),
            ((-5120.0, 2880.0), (1920, 1539)),
        ] {
            let (wire_x, wire_y) =
                ferryx_rd_proto::normalize_client_coordinates(local_x, local_y, 2560.0, 1440.0);
            assert_eq!(map_normalized_to_output(wire_x, wire_y, geometry), expected);
        }
        assert_eq!(map_normalized_to_output(0.0, 0.0, geometry), (1920, 1539));
        assert_eq!(map_normalized_to_output(-2.0, 2.0, geometry), (1920, 100));
    }

    #[test]
    fn maps_outputs_left_of_and_above_the_primary_display() {
        // 1920x1080 output placed left of and above a 2560x1440 primary.
        let geometry = OutputGeometry {
            x: -1920,
            y: -1080,
            width: 1920,
            height: 1080,
            desktop_x: -1920,
            desktop_y: -1080,
            desktop_width: 4480,
            desktop_height: 2520,
        };
        // Top-left of that output maps to the desktop origin, not a clamp.
        assert_eq!(map_normalized_to_output(0.0, 1.0, geometry), (0, 0));
        // Bottom-right stays inside the same output instead of collapsing to x=0.
        assert_eq!(map_normalized_to_output(1.0, 0.0, geometry), (1919, 1079));
        assert_eq!(map_normalized_to_output(0.5, 0.5, geometry), (960, 540));
    }

    #[test]
    fn maps_v3_keycodes_and_modifiers() {
        assert_eq!(macos_keycode_to_evdev(0), Some(KeyCode::KEY_A));
        assert_eq!(macos_keycode_to_evdev(36), Some(KeyCode::KEY_ENTER));
        assert_eq!(macos_keycode_to_evdev(123), Some(KeyCode::KEY_LEFT));
        assert_eq!(macos_keycode_to_evdev(u16::MAX), None);

        assert_eq!(macos_keycode_to_evdev(61), Some(KeyCode::KEY_RIGHTALT));
        assert_eq!(macos_keycode_to_evdev(110), Some(KeyCode::KEY_COMPOSE));
        let reports = modifier_reports(&[
            KeyAction::Press(56),
            KeyAction::Press(61),
            KeyAction::Tap(57),
            KeyAction::Release(56),
        ]);
        let codes: Vec<Vec<(u16, i32)>> = reports
            .iter()
            .map(|report| report.iter().map(|e| (e.code(), e.value())).collect())
            .collect();
        assert_eq!(
            codes,
            [
                vec![
                    (KeyCode::KEY_LEFTSHIFT.code(), 1),
                    (KeyCode::KEY_RIGHTALT.code(), 1),
                    (KeyCode::KEY_CAPSLOCK.code(), 1),
                ],
                vec![
                    (KeyCode::KEY_CAPSLOCK.code(), 0),
                    (KeyCode::KEY_LEFTSHIFT.code(), 0),
                ],
            ]
        );
    }

    #[test]
    fn maps_middle_click_and_reset_button_codes() {
        assert_eq!(KeyCode::BTN_MIDDLE.code(), 0x112);
        assert_eq!(KeyCode::BTN_LEFT.code(), 0x110);
        assert_eq!(KeyCode::BTN_RIGHT.code(), 0x111);
    }

    #[test]
    fn decodes_unicode_bmp_and_supplementary_text() {
        let mut pending = None;
        assert_eq!(decode_utf16_unit(&mut pending, 0x00E9).unwrap(), Some('é'));
        assert_eq!(decode_utf16_unit(&mut pending, 0xD55C).unwrap(), Some('한'));
        assert_eq!(decode_utf16_unit(&mut pending, 0xD83D).unwrap(), None);
        assert_eq!(decode_utf16_unit(&mut pending, 0xDE80).unwrap(), Some('🚀'));
        assert!(decode_utf16_unit(&mut pending, 0xDE80).is_err());
    }

    #[test]
    fn ascii_text_routes_directly_to_evdev() {
        assert_eq!(
            text_input_route('a'),
            TextInputRoute::Evdev(KeyCode::KEY_A, false)
        );
        assert_eq!(
            text_input_route('A'),
            TextInputRoute::Evdev(KeyCode::KEY_A, true)
        );
        assert_eq!(
            text_input_route('!'),
            TextInputRoute::Evdev(KeyCode::KEY_1, true)
        );
        assert_eq!(
            text_input_route('\n'),
            TextInputRoute::Evdev(KeyCode::KEY_ENTER, false)
        );
    }

    #[test]
    fn unmapped_text_routes_to_unicode_backend() {
        for ch in ['é', '한', '🚀'] {
            assert_eq!(text_input_route(ch), TextInputRoute::Unicode);
        }
    }

    #[test]
    fn select_unicode_backend_prefers_wayland_then_x11() {
        assert_eq!(
            select_unicode_backend(Some(OsStr::new("wayland-1")), Some(OsStr::new(":0"))),
            Some(LinuxUnicodeBackend::WaylandWtype)
        );
        assert_eq!(
            select_unicode_backend(Some(OsStr::new("wayland-1")), None),
            Some(LinuxUnicodeBackend::WaylandWtype)
        );
        assert_eq!(
            select_unicode_backend(None, Some(OsStr::new(":0"))),
            Some(LinuxUnicodeBackend::X11Xdotool)
        );
        assert_eq!(
            select_unicode_backend(Some(OsStr::new("")), Some(OsStr::new(":0"))),
            Some(LinuxUnicodeBackend::X11Xdotool)
        );
        assert_eq!(select_unicode_backend(None, None), None);
        assert_eq!(
            select_unicode_backend(Some(OsStr::new("")), Some(OsStr::new(""))),
            None
        );
        assert_eq!(select_unicode_backend(Some(OsStr::new("")), None), None);
        assert_eq!(select_unicode_backend(None, Some(OsStr::new(""))), None);
    }

    #[test]
    fn unicode_batch_coalesces_until_idle_or_cap() {
        let start = Instant::now();
        let mut batch = UnicodeBatch::default();
        assert_eq!(batch.take_if_idle(start), None);
        assert_eq!(batch.push('한', start), None);
        assert_eq!(batch.push('글', start + Duration::from_millis(5)), None);
        // Idle is measured from the last character, not the first.
        assert_eq!(batch.take_if_idle(start + Duration::from_millis(12)), None);
        assert_eq!(
            batch.take_if_idle(start + Duration::from_millis(13)),
            Some("한글".into())
        );
        assert_eq!(batch.take_pending(), None);

        assert_eq!(batch.push('é', start), None);
        assert_eq!(batch.take_pending(), Some("é".into()));
        assert_eq!(batch.take_if_idle(start + Duration::from_secs(1)), None);

        for _ in 1..UNICODE_BATCH_MAX_CHARS {
            assert_eq!(batch.push('é', start), None);
        }
        let full = batch.push('é', start).unwrap();
        assert_eq!(full.chars().count(), UNICODE_BATCH_MAX_CHARS);
        assert_eq!(batch.take_pending(), None);
    }

    #[test]
    fn unicode_worker_is_ordered_nonblocking_and_drains() {
        use std::sync::mpsc;
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Mutex::new(gate_rx);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let mut worker = UnicodeWorker::spawn(move |text| {
            gate_rx.lock().unwrap().recv().unwrap();
            sink.lock().unwrap().push(text.to_owned());
            Ok(())
        });
        // Submitting while the backend is blocked must return immediately.
        worker.submit("a".into());
        worker.submit("b".into());
        worker.submit("c".into());
        assert!(seen.lock().unwrap().is_empty());
        for _ in 0..3 {
            gate_tx.send(()).unwrap();
        }
        worker.wait_idle();
        assert_eq!(*seen.lock().unwrap(), ["a", "b", "c"]);
    }

    #[test]
    fn unicode_worker_drops_when_queue_is_full_without_hanging() {
        use std::sync::mpsc;
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let gate_rx = Mutex::new(gate_rx);
        let mut worker = UnicodeWorker::spawn(move |_| {
            let _ = gate_rx.lock().unwrap().recv();
            Ok(())
        });
        for _ in 0..UNICODE_QUEUE_DEPTH * 2 {
            worker.submit("x".into());
        }
        drop(gate_tx);
        worker.wait_idle();
    }

    #[test]
    fn non_text_events_flush_pending_unicode() {
        assert!(!flushes_pending_text(InputEventType::UnicodeChar));
        for event_type in [
            InputEventType::KeyDown,
            InputEventType::KeyUp,
            InputEventType::FlagsChanged,
            InputEventType::MouseMove,
            InputEventType::LeftMouseDown,
            InputEventType::ScrollWheel,
            InputEventType::Reset,
        ] {
            assert!(flushes_pending_text(event_type));
        }
    }

    #[test]
    fn wheel_pixels_have_correct_sign_and_magnitude() {
        let mut vertical = WheelAccumulator::default();
        let mut horizontal = WheelAccumulator::default();
        assert_eq!(vertical.convert(-100.0), (-120, -1));
        assert_eq!(horizontal.convert(100.0), (120, 1));
        assert_eq!(vertical.convert(200.0), (240, 2));
    }

    #[test]
    fn wheel_accumulates_subpixel_and_subnotch_remainders() {
        let mut wheel = WheelAccumulator::default();
        assert_eq!(wheel.convert(0.5), (0, 0));
        assert_eq!(wheel.convert(0.5), (1, 0));
        assert_eq!(wheel.convert(49.0), (59, 0));
        assert_eq!(wheel.convert(50.0), (60, 1));
        assert_eq!(wheel.convert(-50.0), (-60, 0));
        assert_eq!(wheel.convert(50.0), (60, 0));
    }

    #[test]
    fn maps_volume_and_extended_function_keys() {
        for (index, key) in [
            KeyCode::KEY_PLAYPAUSE,
            KeyCode::KEY_NEXTSONG,
            KeyCode::KEY_PREVIOUSSONG,
            KeyCode::KEY_STOPCD,
            KeyCode::KEY_BACK,
            KeyCode::KEY_FORWARD,
            KeyCode::KEY_REFRESH,
            KeyCode::KEY_STOP,
            KeyCode::KEY_SEARCH,
            KeyCode::KEY_BOOKMARKS,
            KeyCode::KEY_HOMEPAGE,
            KeyCode::KEY_F21,
            KeyCode::KEY_F22,
            KeyCode::KEY_F23,
            KeyCode::KEY_F24,
            KeyCode::KEY_SYSRQ,
            KeyCode::KEY_SCROLLLOCK,
            KeyCode::KEY_PAUSE,
            KeyCode::KEY_HANGEUL,
            KeyCode::KEY_HANJA,
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(macos_keycode_to_evdev(0x100 + index as u16), Some(key));
        }
        for (code, key) in [
            (72, KeyCode::KEY_VOLUMEUP),
            (73, KeyCode::KEY_VOLUMEDOWN),
            (74, KeyCode::KEY_MUTE),
            (90, KeyCode::KEY_F20),
            (93, KeyCode::KEY_YEN),
            (94, KeyCode::KEY_RO),
            (95, KeyCode::KEY_KPCOMMA),
            (102, KeyCode::KEY_MUHENKAN),
            (104, KeyCode::KEY_HENKAN),
        ] {
            assert_eq!(macos_keycode_to_evdev(code), Some(key));
        }
    }

    #[test]
    fn ascii_to_evdev_maps_alphanumerics_and_symbols() {
        assert_eq!(ascii_to_evdev('a'), Some((KeyCode::KEY_A, false)));
        assert_eq!(ascii_to_evdev('A'), Some((KeyCode::KEY_A, true)));
        assert_eq!(ascii_to_evdev('1'), Some((KeyCode::KEY_1, false)));
        assert_eq!(ascii_to_evdev('!'), Some((KeyCode::KEY_1, true)));
        assert_eq!(ascii_to_evdev(' '), Some((KeyCode::KEY_SPACE, false)));
        assert_eq!(ascii_to_evdev('\n'), Some((KeyCode::KEY_ENTER, false)));
        assert_eq!(ascii_to_evdev('한'), None);
    }

    #[test]
    fn virtual_wheel_registers_pointer_buttons_for_libinput_mouse_classification() {
        let keys = virtual_wheel_keys();
        assert!(keys.contains(KeyCode::BTN_LEFT));
        assert!(keys.contains(KeyCode::BTN_RIGHT));
        assert!(keys.contains(KeyCode::BTN_MIDDLE));
    }

    #[test]
    fn discrete_wheel_emits_full_notch_immediately_while_pixel_accumulates() {
        let mut wheel = WheelAccumulator::default();
        assert_eq!(wheel.convert_for_unit(-10.0, true), (-120, -1));
        assert_eq!(wheel.convert_for_unit(10.0, true), (120, 1));
        assert_eq!(wheel.convert_for_unit(-120.0, true), (-120, -1));
        assert_eq!(wheel.convert_for_unit(-200.0, true), (-240, -2));
        // Pixel mode still uses accumulator and does not jump to a notch on tiny delta.
        assert_eq!(wheel.convert_for_unit(10.0, false), (12, 0));
    }

    #[test]
    fn unicode_text_keeps_mixed_string_intact_uses_delay_12_and_falls_back() {
        assert_eq!(WAYLAND_UNICODE_TIMEOUT, Duration::from_millis(500));
        assert_eq!(
            xdotool_type_args("hi 한글"),
            ["type", "--clearmodifiers", "--delay", "12", "--", "hi 한글"]
        );

        // Primary receives entire mixed ASCII + CJK + emoji string without splitting.
        let mut primary_seen = String::new();
        let mut fallback_called = false;
        inject_unicode_text_with(
            "hello 안녕 🚀",
            |s| {
                primary_seen = s.to_owned();
                Ok(())
            },
            |_| {
                fallback_called = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(primary_seen, "hello 안녕 🚀");
        assert!(!fallback_called);

        // Primary failure triggers clipboard paste fallback with the full string.
        let mut fallback_seen = String::new();
        inject_unicode_text_with(
            "test 한글",
            |_| Err(io::Error::new(io::ErrorKind::NotFound, "wtype missing")),
            |s| {
                fallback_seen = s.to_owned();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(fallback_seen, "test 한글");
    }
}
