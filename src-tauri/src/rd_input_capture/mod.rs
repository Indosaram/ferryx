//! Cross-platform native keyboard capture policy and platform hooks for Remote Desktop.
//!
//! - macOS: augments the `NSEvent` local monitor with an Accessibility-gated `CGEventTap` active
//!   exclusively while a focused Ferryx window is in fullscreen RD capture.
//! - Windows: lazy `WH_KEYBOARD_LL` hook active only while a Ferryx app window is foreground and
//!   capturing RD input (windowed shortcuts or fullscreen all-keys).
//! - Linux: GTK `key-press-event` / `key-release-event` capture on app windows plus a best-effort
//!   fullscreen `gdk::Seat` keyboard grab.

use crate::ipc::remote_desktop::{RdCaptureMode, RemoteDesktopState};

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "linux")]
pub mod linux;

/// Modifier bits matching `ferryx_rd_proto::Modifiers`.
#[allow(dead_code)]
pub const MOD_SHIFT: u16 = 1 << 0;
#[allow(dead_code)]
pub const MOD_CTRL: u16 = 1 << 1;
#[allow(dead_code)]
pub const MOD_ALT: u16 = 1 << 2;
#[allow(dead_code)]
pub const MOD_META: u16 = 1 << 3;
#[allow(dead_code)]
pub const MOD_CAPS_LOCK: u16 = 1 << 4;

/// Wire/macOS virtual key codes used by local escape hatches and special-key policies.
#[allow(dead_code)]
pub const KEY_S: u16 = 1;
#[allow(dead_code)]
pub const KEY_F: u16 = 3;
#[allow(dead_code)]
pub const KEY_TAB: u16 = 48;
#[allow(dead_code)]
pub const KEY_ESCAPE: u16 = 53;
#[allow(dead_code)]
pub const KEY_META_RIGHT: u16 = 54;
#[allow(dead_code)]
pub const KEY_META_LEFT: u16 = 55;
#[allow(dead_code)]
pub const KEY_SHIFT_LEFT: u16 = 56;
#[allow(dead_code)]
pub const KEY_CAPS_LOCK: u16 = 57;
#[allow(dead_code)]
pub const KEY_ALT_LEFT: u16 = 58;
#[allow(dead_code)]
pub const KEY_CTRL_LEFT: u16 = 59;
#[allow(dead_code)]
pub const KEY_SHIFT_RIGHT: u16 = 60;
#[allow(dead_code)]
pub const KEY_ALT_RIGHT: u16 = 61;
#[allow(dead_code)]
pub const KEY_CTRL_RIGHT: u16 = 62;
#[allow(dead_code)]
pub const KEY_FN: u16 = 63;

/// `Ctrl+Shift+Alt+S` (without Meta) toggles the local RD stats HUD and is never forwarded.
#[allow(dead_code)]
pub fn is_local_stats_shortcut(wire_key: u16, mod_bits: u16) -> bool {
    wire_key == KEY_S
        && (mod_bits & MOD_CTRL != 0)
        && (mod_bits & MOD_SHIFT != 0)
        && (mod_bits & MOD_ALT != 0)
        && (mod_bits & MOD_META == 0)
}

/// `Ctrl+Shift+Alt+F` (without Meta) exits RD fullscreen locally and is never forwarded.
#[allow(dead_code)]
pub fn is_local_fullscreen_exit_shortcut(wire_key: u16, mod_bits: u16) -> bool {
    wire_key == KEY_F
        && (mod_bits & MOD_CTRL != 0)
        && (mod_bits & MOD_SHIFT != 0)
        && (mod_bits & MOD_ALT != 0)
        && (mod_bits & MOD_META == 0)
}

/// Returns `true` when the chord is reserved for local RD controls (stats HUD or fullscreen exit).
#[allow(dead_code)]
pub fn is_local_escape_hatch(mode: RdCaptureMode, wire_key: u16, mod_bits: u16) -> bool {
    is_local_stats_shortcut(wire_key, mod_bits)
        || (mode == RdCaptureMode::Fullscreen
            && is_local_fullscreen_exit_shortcut(wire_key, mod_bits))
}

/// Returns `true` for wire key codes representing modifier keys.
#[allow(dead_code)]
pub fn is_modifier_wire_key(wire_key: u16) -> bool {
    matches!(
        wire_key,
        KEY_META_RIGHT
            | KEY_META_LEFT
            | KEY_SHIFT_LEFT
            | KEY_CAPS_LOCK
            | KEY_ALT_LEFT
            | KEY_CTRL_LEFT
            | KEY_SHIFT_RIGHT
            | KEY_ALT_RIGHT
            | KEY_CTRL_RIGHT
            | KEY_FN
    )
}

/// Function, media, and system keys that WindowServer / browsers intercept even without modifiers.
#[allow(dead_code)]
pub fn is_system_special_wire_key(wire_key: u16) -> bool {
    matches!(
        wire_key,
        // F1..F20
        64 | 79
            | 80
            | 90
            | 96
            | 97
            | 98
            | 99
            | 100
            | 101
            | 103
            | 105
            | 106
            | 107
            | 109
            | 111
            | 113
            | 118
            | 120
            | 122
            // NumLock / Volume / ContextMenu / Insert / Navigation
            | 71
            | 72
            | 73
            | 74
            | 110
            | 114
            | 115
            | 116
            | 117
            | 119
            | 121
            // Extended keys (F21-F24, PrintScreen, ScrollLock, Pause, Hangul/Hanja, Media/Browser)
            | 0x100..=ferryx_rd_proto::extended_keys::LAST
    )
}

/// Unmodified non-text special keys captured in fullscreen mode (Tab plus system/function keys).
/// Bare `Escape` stays with the WebView so pointer-lock Escape and IME cancellation keep working;
/// `RemoteDesktopPane` forwards bare `Escape` (including via its fullscreen window listener) when
/// neither pointer lock nor an IME composition is active, while modified `Ctrl`/`Alt`/`Cmd+Escape`
/// chords remain captured natively.
#[allow(dead_code)]
pub fn is_fullscreen_special_wire_key(wire_key: u16) -> bool {
    wire_key == KEY_TAB || is_system_special_wire_key(wire_key)
}

/// Whether macOS `NSEvent::addLocalMonitor` should intercept and forward this key directly to RD.
#[allow(dead_code)]
pub fn should_capture_macos_local_key(
    mode: RdCaptureMode,
    wire_key: u16,
    mod_bits: u16,
    has_marked_text: bool,
) -> bool {
    if mode == RdCaptureMode::Off
        || is_modifier_wire_key(wire_key)
        || is_local_escape_hatch(mode, wire_key, mod_bits)
    {
        return false;
    }
    let has_cmd_ctrl_alt = (mod_bits & (MOD_META | MOD_CTRL | MOD_ALT)) != 0;
    if has_cmd_ctrl_alt {
        return true;
    }
    if has_marked_text {
        return false;
    }
    mode == RdCaptureMode::Fullscreen && is_fullscreen_special_wire_key(wire_key)
}

/// Whether macOS fullscreen `CGEventTap` should intercept this key before WindowServer/Dock/Spotlight.
///
/// Leaves unmodified `Escape`/`Tab` and plain typing to `NSEvent` + WKWebView so local Korean/CJK
/// IME composition and candidate menus continue working cleanly, while intercepting all modified
/// chords (`Cmd+Tab`, `Cmd+Space`, `Ctrl+Space`, `Ctrl+Arrows`, `Cmd+Q/H/M/W/T`, `Option+*`, etc.)
/// and system/function keys (`F3`, `F11`, `F12`, Volume, etc.).
#[allow(dead_code)]
pub fn should_capture_macos_tap_key(wire_key: u16, mod_bits: u16) -> bool {
    if is_modifier_wire_key(wire_key)
        || is_local_escape_hatch(RdCaptureMode::Fullscreen, wire_key, mod_bits)
    {
        return false;
    }
    let has_cmd_ctrl_alt = (mod_bits & (MOD_META | MOD_CTRL | MOD_ALT)) != 0;
    has_cmd_ctrl_alt || is_system_special_wire_key(wire_key)
}

/// Whether Windows `WH_KEYBOARD_LL` should intercept this key for RD.
#[allow(dead_code)]
pub fn should_capture_windows_key(
    mode: RdCaptureMode,
    vk: u16,
    extended: bool,
    mod_bits: u16,
) -> bool {
    if mode == RdCaptureMode::Off {
        return false;
    }
    let Some(wire_key) = windows_vk_to_wire(vk, extended) else {
        return false;
    };
    if is_local_escape_hatch(mode, wire_key, mod_bits) {
        return false;
    }
    let ctrl = mod_bits & MOD_CTRL != 0;
    let alt = mod_bits & MOD_ALT != 0;
    let meta = mod_bits & MOD_META != 0;
    match mode {
        RdCaptureMode::Off => false,
        RdCaptureMode::Fullscreen => {
            // Bare Windows keys would open the local Start Menu in fullscreen; all other modifier
            // keys (Shift/Ctrl/Alt/CapsLock) must pass through so GetAsyncKeyState and WebView2
            // stay in sync and local escape hatches (Ctrl+Shift+Alt+F/S) keep working.
            if matches!(vk, 0x5B | 0x5C) {
                return true;
            }
            if is_modifier_wire_key(wire_key) {
                return false;
            }
            if ctrl || alt || meta {
                return true;
            }
            is_fullscreen_special_wire_key(wire_key)
        }
        RdCaptureMode::Windowed => {
            if is_modifier_wire_key(wire_key) {
                return false;
            }
            // Capture Ctrl chords (WebView2/app shortcuts), Alt window/navigation chords,
            // function keys (F1-F24), and PrintScreen; leave Win+*, Alt+Tab, and AltGr
            // (Ctrl+Alt on international Windows layouts) to Windows.
            if ctrl && !alt {
                return true;
            }
            if alt && !ctrl && matches!(vk, 0x0D | 0x1B | 0x20 | 0x25 | 0x27) {
                return true;
            }
            !(ctrl && alt) && matches!(vk, 0x2C | 0x70..=0x87)
        }
    }
}

/// Whether Linux GTK `key-press-event` should intercept this key for RD.
#[allow(dead_code)]
pub fn should_capture_linux_key(
    mode: RdCaptureMode,
    wire_key: u16,
    mod_bits: u16,
    composing: bool,
) -> bool {
    if mode == RdCaptureMode::Off
        || is_modifier_wire_key(wire_key)
        || is_local_escape_hatch(mode, wire_key, mod_bits)
    {
        return false;
    }
    let ctrl = mod_bits & MOD_CTRL != 0;
    let alt = mod_bits & MOD_ALT != 0;
    let meta = mod_bits & MOD_META != 0;
    match mode {
        RdCaptureMode::Off => false,
        RdCaptureMode::Fullscreen => {
            if ctrl || alt || meta {
                return true;
            }
            if composing {
                return false;
            }
            is_fullscreen_special_wire_key(wire_key)
        }
        RdCaptureMode::Windowed => {
            if ctrl || alt || meta {
                return true;
            }
            if composing {
                return false;
            }
            is_system_special_wire_key(wire_key)
        }
    }
}

/// Converts a Win32 virtual-key code (+ `LLKHF_EXTENDED` flag) to the RD wire key code.
/// Delegates to `ferryx_rd_host::windows_logic::vk_to_macos_keycode` as the single source of truth.
#[allow(dead_code)]
pub fn windows_vk_to_wire(vk: u16, extended: bool) -> Option<u16> {
    match vk {
        0x0D => Some(if extended { 76 } else { 36 }),
        0x10 => Some(KEY_SHIFT_LEFT),
        0x11 => Some(KEY_CTRL_LEFT),
        0x12 => Some(KEY_ALT_LEFT),
        other => ferryx_rd_host::windows_logic::vk_to_macos_keycode(other),
    }
}

/// Converts a Linux evdev key code (`hardware_keycode - 8` in GTK/XKB) to the RD wire key code.
#[allow(dead_code)]
pub fn evdev_keycode_to_wire(evdev_code: u16) -> Option<u16> {
    use ferryx_rd_proto::extended_keys::*;
    Some(match evdev_code {
        1 => 53,   // KEY_ESC
        2 => 18,   // KEY_1
        3 => 19,   // KEY_2
        4 => 20,   // KEY_3
        5 => 21,   // KEY_4
        6 => 23,   // KEY_5
        7 => 22,   // KEY_6
        8 => 26,   // KEY_7
        9 => 28,   // KEY_8
        10 => 25,  // KEY_9
        11 => 29,  // KEY_0
        12 => 27,  // KEY_MINUS
        13 => 24,  // KEY_EQUAL
        14 => 51,  // KEY_BACKSPACE
        15 => 48,  // KEY_TAB
        16 => 12,  // KEY_Q
        17 => 13,  // KEY_W
        18 => 14,  // KEY_E
        19 => 15,  // KEY_R
        20 => 17,  // KEY_T
        21 => 16,  // KEY_Y
        22 => 32,  // KEY_U
        23 => 34,  // KEY_I
        24 => 31,  // KEY_O
        25 => 35,  // KEY_P
        26 => 33,  // KEY_LEFTBRACE
        27 => 30,  // KEY_RIGHTBRACE
        28 => 36,  // KEY_ENTER
        29 => 59,  // KEY_LEFTCTRL
        30 => 0,   // KEY_A
        31 => 1,   // KEY_S
        32 => 2,   // KEY_D
        33 => 3,   // KEY_F
        34 => 5,   // KEY_G
        35 => 4,   // KEY_H
        36 => 38,  // KEY_J
        37 => 40,  // KEY_K
        38 => 37,  // KEY_L
        39 => 41,  // KEY_SEMICOLON
        40 => 39,  // KEY_APOSTROPHE
        41 => 50,  // KEY_GRAVE
        42 => 56,  // KEY_LEFTSHIFT
        43 => 42,  // KEY_BACKSLASH
        44 => 6,   // KEY_Z
        45 => 7,   // KEY_X
        46 => 8,   // KEY_C
        47 => 9,   // KEY_V
        48 => 11,  // KEY_B
        49 => 45,  // KEY_N
        50 => 46,  // KEY_M
        51 => 43,  // KEY_COMMA
        52 => 47,  // KEY_DOT
        53 => 44,  // KEY_SLASH
        54 => 60,  // KEY_RIGHTSHIFT
        55 => 67,  // KEY_KPASTERISK
        56 => 58,  // KEY_LEFTALT
        57 => 49,  // KEY_SPACE
        58 => 57,  // KEY_CAPSLOCK
        59 => 122, // KEY_F1
        60 => 120, // KEY_F2
        61 => 99,  // KEY_F3
        62 => 118, // KEY_F4
        63 => 96,  // KEY_F5
        64 => 97,  // KEY_F6
        65 => 98,  // KEY_F7
        66 => 100, // KEY_F8
        67 => 101, // KEY_F9
        68 => 109, // KEY_F10
        69 => 71,  // KEY_NUMLOCK
        70 => SCROLL_LOCK,
        71 => 89,  // KEY_KP7
        72 => 91,  // KEY_KP8
        73 => 92,  // KEY_KP9
        74 => 78,  // KEY_KPMINUS
        75 => 86,  // KEY_KP4
        76 => 87,  // KEY_KP5
        77 => 88,  // KEY_KP6
        78 => 69,  // KEY_KPPLUS
        79 => 83,  // KEY_KP1
        80 => 84,  // KEY_KP2
        81 => 85,  // KEY_KP3
        82 => 82,  // KEY_KP0
        83 => 65,  // KEY_KPDOT
        86 => 10,  // KEY_102ND
        87 => 103, // KEY_F11
        88 => 111, // KEY_F12
        89 => 94,  // KEY_RO
        92 => 104, // KEY_HENKAN
        94 => 102, // KEY_MUHENKAN
        96 => 76,  // KEY_KPENTER
        97 => 62,  // KEY_RIGHTCTRL
        98 => 75,  // KEY_KPSLASH
        99 => PRINT_SCREEN,
        100 => 61,  // KEY_RIGHTALT
        102 => 115, // KEY_HOME
        103 => 126, // KEY_UP
        104 => 116, // KEY_PAGEUP
        105 => 123, // KEY_LEFT
        106 => 124, // KEY_RIGHT
        107 => 119, // KEY_END
        108 => 125, // KEY_DOWN
        109 => 121, // KEY_PAGEDOWN
        110 => 114, // KEY_INSERT
        111 => 117, // KEY_DELETE
        113 => 74,  // KEY_MUTE
        114 => 73,  // KEY_VOLUMEDOWN
        115 => 72,  // KEY_VOLUMEUP
        117 => 81,  // KEY_KPEQUAL
        119 => PAUSE,
        121 => 95, // KEY_KPCOMMA
        122 => HANGUL,
        123 => HANJA,
        124 => 93,  // KEY_YEN
        125 => 55,  // KEY_LEFTMETA
        126 => 54,  // KEY_RIGHTMETA
        127 => 110, // KEY_COMPOSE
        128 => BROWSER_STOP,
        156 => BROWSER_FAVORITES,
        158 => BROWSER_BACK,
        159 => BROWSER_FORWARD,
        163 => MEDIA_NEXT,
        164 => MEDIA_PLAY_PAUSE,
        165 => MEDIA_PREVIOUS,
        166 => MEDIA_STOP,
        172 => BROWSER_HOME,
        173 => BROWSER_REFRESH,
        183 => 105, // KEY_F13
        184 => 107, // KEY_F14
        185 => 113, // KEY_F15
        186 => 106, // KEY_F16
        187 => 64,  // KEY_F17
        188 => 79,  // KEY_F18
        189 => 80,  // KEY_F19
        190 => 90,  // KEY_F20
        191 => F21,
        192 => F22,
        193 => F23,
        194 => F24,
        217 => BROWSER_SEARCH,
        _ => return None,
    })
}

/// Initializes platform-level RD keyboard capture (called once during desktop app setup).
pub fn init<R: tauri::Runtime>(app: &tauri::AppHandle<R>, rd_state: &RemoteDesktopState) {
    #[cfg(target_os = "macos")]
    macos::init(app, rd_state);

    #[cfg(target_os = "windows")]
    windows::init(app, rd_state);

    #[cfg(target_os = "linux")]
    linux::init(app, rd_state);

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    let _ = (app, rd_state);
}

/// Registers an app window for platform-level RD keyboard capture (called from `configure_app_window`).
pub fn register_window<R: tauri::Runtime>(window: &tauri::WebviewWindow<R>) {
    #[cfg(target_os = "windows")]
    windows::register_window(window);

    #[cfg(target_os = "linux")]
    linux::register_window(window);

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let _ = window;
}

/// Unregisters an app window when it is destroyed.
pub fn unregister_window<R: tauri::Runtime>(window: &tauri::Window<R>) {
    #[cfg(target_os = "windows")]
    windows::unregister_window(window);

    #[cfg(target_os = "linux")]
    linux::unregister_window(window);

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let _ = window;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_escape_hatches_match_stats_and_fullscreen_exit_only() {
        let ctrl_shift_alt = MOD_CTRL | MOD_SHIFT | MOD_ALT;
        assert!(is_local_stats_shortcut(KEY_S, ctrl_shift_alt));
        assert!(!is_local_stats_shortcut(KEY_S, ctrl_shift_alt | MOD_META));
        assert!(!is_local_stats_shortcut(34 /* KeyI */, ctrl_shift_alt));

        assert!(is_local_fullscreen_exit_shortcut(KEY_F, ctrl_shift_alt));
        assert!(!is_local_escape_hatch(
            RdCaptureMode::Windowed,
            KEY_F,
            ctrl_shift_alt
        ));
        assert!(is_local_escape_hatch(
            RdCaptureMode::Fullscreen,
            KEY_F,
            ctrl_shift_alt
        ));
        assert!(is_local_escape_hatch(
            RdCaptureMode::Windowed,
            KEY_S,
            ctrl_shift_alt
        ));
    }

    #[test]
    fn macos_local_policy_captures_cmd_ctrl_alt_even_with_marked_text_and_fullscreen_specials() {
        // Cmd+W, Ctrl+C, Option+E, Option+Tab captured even when Korean IME has marked text.
        assert!(should_capture_macos_local_key(
            RdCaptureMode::Windowed,
            13, /* KeyW */
            MOD_META,
            true
        ));
        assert!(should_capture_macos_local_key(
            RdCaptureMode::Windowed,
            8, /* KeyC */
            MOD_CTRL,
            true
        ));
        assert!(should_capture_macos_local_key(
            RdCaptureMode::Windowed,
            14, /* KeyE */
            MOD_ALT,
            true
        ));
        assert!(should_capture_macos_local_key(
            RdCaptureMode::Windowed,
            KEY_TAB,
            MOD_ALT,
            false
        ));

        // Escape hatches stay local.
        let hatch = MOD_CTRL | MOD_SHIFT | MOD_ALT;
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Windowed,
            KEY_S,
            hatch,
            false
        ));
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            KEY_F,
            hatch,
            false
        ));

        // Unmodified Tab/F11 captured in fullscreen when not composing, but pass to IME while
        // marked text exists; bare Escape stays with WebView (pointer lock / IME / DOM forward)
        // while modified Escape chords still capture natively.
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            KEY_ESCAPE,
            0,
            false
        ));
        assert!(should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            KEY_ESCAPE,
            MOD_ALT,
            false
        ));
        assert!(should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            KEY_TAB,
            0,
            false
        ));
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            KEY_TAB,
            0,
            true
        ));
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Windowed,
            KEY_TAB,
            0,
            false
        ));
        // Modifier keys themselves and plain typing never hijack KeyDown capture.
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            KEY_CTRL_LEFT,
            MOD_CTRL,
            false
        ));
        assert!(!should_capture_macos_local_key(
            RdCaptureMode::Fullscreen,
            0, /* KeyA */
            0,
            false
        ));
    }

    #[test]
    fn macos_tap_policy_intercepts_system_chords_but_keeps_escape_hatches_and_plain_ime_local() {
        assert!(should_capture_macos_tap_key(KEY_TAB, MOD_META));
        assert!(should_capture_macos_tap_key(49 /* Space */, MOD_META));
        assert!(should_capture_macos_tap_key(49 /* Space */, MOD_CTRL));
        assert!(should_capture_macos_tap_key(126 /* Up */, MOD_CTRL));
        assert!(should_capture_macos_tap_key(99 /* F3 */, 0));
        assert!(should_capture_macos_tap_key(103 /* F11 */, 0));
        assert!(!should_capture_macos_tap_key(KEY_META_LEFT, MOD_META));
        assert!(!should_capture_macos_tap_key(KEY_ESCAPE, 0));
        assert!(!should_capture_macos_tap_key(KEY_TAB, 0));
        assert!(!should_capture_macos_tap_key(0 /* KeyA */, 0));
        assert!(!should_capture_macos_tap_key(
            KEY_F,
            MOD_CTRL | MOD_SHIFT | MOD_ALT
        ));
        assert!(!should_capture_macos_tap_key(
            KEY_S,
            MOD_CTRL | MOD_SHIFT | MOD_ALT
        ));
    }

    #[test]
    fn windows_policy_differentiates_windowed_vs_fullscreen_and_maps_vks() {
        // Windowed: Ctrl+W, Alt+F4, F12 captured; Alt+Tab and bare Win left to local Windows.
        assert!(should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x57, /* W */
            false,
            MOD_CTRL
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x73, /* F4 */
            false,
            MOD_ALT
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x7B, /* F12 */
            false,
            0
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x09, /* Tab */
            false,
            MOD_ALT
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x5B, /* LWIN */
            true,
            MOD_META
        ));

        // Fullscreen: bare Win, Alt+Tab, Ctrl+Escape, Win+D, Tab captured; Shift/Ctrl/Alt
        // modifier keys, bare Escape (pointer-lock/DOM), and escape hatches stay local.
        assert!(should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x5B,
            true,
            MOD_META
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x44, /* D */
            false,
            MOD_META
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x09,
            false,
            MOD_ALT
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x09,
            false,
            0
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x1B, /* Ctrl+Esc (Start Menu) */
            false,
            MOD_CTRL
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x1B, /* Bare Escape stays with WebView */
            false,
            0
        ));
        // Shift/Ctrl/Alt must never be swallowed in fullscreen so GetAsyncKeyState and
        // Ctrl+Shift+Alt+F/S remain functional.
        assert!(!should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0xA2, /* LCONTROL */
            false,
            MOD_CTRL
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0xA0, /* LSHIFT while Ctrl held */
            false,
            MOD_CTRL | MOD_SHIFT
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0xA4, /* LMENU while Ctrl+Shift held */
            false,
            MOD_CTRL | MOD_SHIFT | MOD_ALT
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x46, /* F */
            false,
            MOD_CTRL | MOD_SHIFT | MOD_ALT
        ));
        assert!(!should_capture_windows_key(
            RdCaptureMode::Fullscreen,
            0x41, /* A */
            false,
            0
        ));

        // Extended Enter maps to NumpadEnter (76), regular Enter maps to Return (36).
        assert_eq!(windows_vk_to_wire(0x0D, false), Some(36));
        assert_eq!(windows_vk_to_wire(0x0D, true), Some(76));
        // Windowed mode must NOT swallow Windows AltGr (Ctrl+Alt) on Alt-captured keys such as Space.
        assert!(!should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x20, /* Space with AltGr = Ctrl+Alt */
            false,
            MOD_CTRL | MOD_ALT
        ));
        assert!(should_capture_windows_key(
            RdCaptureMode::Windowed,
            0x20, /* Plain Alt+Space still captured */
            false,
            MOD_ALT
        ));
        assert_eq!(
            windows_vk_to_wire(0x2C, true),
            Some(ferryx_rd_proto::extended_keys::PRINT_SCREEN)
        );
        assert_eq!(windows_vk_to_wire(0x1C, false), Some(104));
        assert_eq!(windows_vk_to_wire(0x1D, false), Some(102));
    }

    #[test]
    fn linux_policy_and_evdev_mapping_cover_shortcuts_fullscreen_and_cjk_keys() {
        assert_eq!(evdev_keycode_to_wire(1), Some(KEY_ESCAPE));
        assert_eq!(evdev_keycode_to_wire(15), Some(KEY_TAB));
        assert_eq!(evdev_keycode_to_wire(30), Some(0)); // KEY_A
        assert_eq!(evdev_keycode_to_wire(124), Some(93)); // KEY_YEN
        assert_eq!(evdev_keycode_to_wire(89), Some(94)); // KEY_RO
        assert_eq!(evdev_keycode_to_wire(121), Some(95)); // KEY_KPCOMMA
        assert_eq!(evdev_keycode_to_wire(94), Some(102)); // KEY_MUHENKAN
        assert_eq!(evdev_keycode_to_wire(92), Some(104)); // KEY_HENKAN
        assert_eq!(
            evdev_keycode_to_wire(99),
            Some(ferryx_rd_proto::extended_keys::PRINT_SCREEN)
        );

        assert!(should_capture_linux_key(
            RdCaptureMode::Windowed,
            13, /* KeyW */
            MOD_CTRL,
            false
        ));
        assert!(should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_TAB,
            MOD_ALT,
            false
        ));
        assert!(should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_TAB,
            0,
            false
        ));
        assert!(!should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_TAB,
            0,
            true
        ));
        assert!(!should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_ESCAPE,
            0,
            false
        ));
        assert!(should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_ESCAPE,
            MOD_ALT,
            false
        ));
        // Modifier keys must pass through to GTK/WebKitGTK even while another modifier is held.
        assert!(!should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_SHIFT_LEFT,
            MOD_CTRL | MOD_SHIFT,
            false
        ));
        assert!(!should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_ALT_LEFT,
            MOD_CTRL | MOD_SHIFT | MOD_ALT,
            false
        ));
        assert!(!should_capture_linux_key(
            RdCaptureMode::Fullscreen,
            KEY_F,
            MOD_CTRL | MOD_SHIFT | MOD_ALT,
            false
        ));
    }
}
