//! Pure encodings shared by the bridge, the frame channel and the input path.
use std::collections::BTreeSet;

use ferryx_rd_proto::{InputEvent, InputEventType, Modifiers, StreamCodecPreference};
use serde::{Deserialize, Serialize};

/// Frame channel message kinds (byte 0).
pub const FRAME_KIND_VIDEO: u8 = 0x01;
pub const FRAME_KIND_STATUS: u8 = 0x02;
/// `0x03` then UTF-8 JSON [`RdSessionMeta`].
pub const FRAME_KIND_META: u8 = 0x03;
/// `0x04, u32 sampleRate, u16 channels` (little endian) then interleaved f32 LE PCM.
pub const FRAME_KIND_AUDIO: u8 = 0x04;
/// `0x05` then UTF-8 JSON `{"text"}`.
pub const FRAME_KIND_CLIPBOARD: u8 = 0x05;
/// `0x06` then the UTF-8 JSON cursor payload built by `RdCursorEncoder`.
pub const FRAME_KIND_CURSOR: u8 = 0x06;
/// `0x07` then `u32 width, u32 height` (little endian): the native surface presented a
/// frame of a new size, so the renderer drops its canvas and maps input to that size.
pub const FRAME_KIND_NATIVE_PRESENTED: u8 = 0x07;
/// `0x08` then raw PNG bytes of a remote clipboard image.
pub const FRAME_KIND_CLIPBOARD_IMAGE: u8 = 0x08;
/// `0x09` then UTF-8 JSON `{"level": "error" | "info", "message": "..."}`.
pub const FRAME_KIND_NOTICE: u8 = 0x09;
/// Stream bridge channels (byte 0) and the TCP chunk cap of the gateway contract.
pub const BRIDGE_TCP: u8 = 0x01;
pub const BRIDGE_UDP: u8 = 0x02;
pub const MAX_TCP_CHUNK: usize = 60_000;
pub const MAX_CLIPBOARD_BYTES: usize = ferryx_rd_proto::MAX_CLIPBOARD_TEXT_BYTES;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdDisplayInfo {
    pub index: u8,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// One host display mode; `width`/`height` are backing pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdDisplayMode {
    pub width: u32,
    pub height: u32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub refresh_millihertz: u32,
}

impl From<ferryx_rd_proto::DisplayMode> for RdDisplayMode {
    fn from(mode: ferryx_rd_proto::DisplayMode) -> Self {
        Self {
            width: mode.width,
            height: mode.height,
            logical_width: mode.logical_width,
            logical_height: mode.logical_height,
            refresh_millihertz: mode.refresh_millihertz,
        }
    }
}

impl From<RdDisplayMode> for ferryx_rd_proto::DisplayMode {
    fn from(mode: RdDisplayMode) -> Self {
        Self {
            width: mode.width,
            height: mode.height,
            logical_width: mode.logical_width,
            logical_height: mode.logical_height,
            refresh_millihertz: mode.refresh_millihertz,
        }
    }
}

/// The modes a host display offers; present only for hosts that can switch modes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdDisplayModes {
    pub display_index: u8,
    pub custom_allowed: bool,
    pub changed: bool,
    pub current: RdDisplayMode,
    pub modes: Vec<RdDisplayMode>,
}

/// Who owns input on the host. An empty `owner_id` means nobody does and every viewer may type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdControlOwner {
    pub owner_id: String,
    pub is_you: bool,
}

impl From<ferryx_rd_proto::ControlOwnerChanged> for RdControlOwner {
    fn from(change: ferryx_rd_proto::ControlOwnerChanged) -> Self {
        Self {
            owner_id: change.owner_id,
            is_you: change.is_you,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdSessionMeta {
    /// The path carrying media (`"direct"` or `"relay"`), or the last known one.
    pub route: String,
    /// Why `route` is in use; `None` until the session is first ready.
    #[serde(default)]
    pub route_reason: Option<String>,
    pub host_name: String,
    pub displays: Vec<RdDisplayInfo>,
    pub active_display: u8,
    pub supports_stream_options: bool,
    pub width: u32,
    pub height: u32,
    pub codec: Option<String>,
    pub target_fps: u16,
    pub scale_permille: u16,
    pub jpeg_quality: u8,
    pub max_present_fps: u32,
    pub fps: u32,
    pub rtt_ms: Option<f64>,
    pub packet_loss_ratio: Option<f64>,
    pub clipboard_allowed: bool,
    /// False while the host refuses this viewer's keyboard or mouse.
    pub input_allowed: bool,
    /// The host cannot inject input at all, so allowing it there would change nothing.
    pub input_unavailable: bool,
    /// `None` from a host without control ownership.
    #[serde(default)]
    pub control_owner: Option<RdControlOwner>,
    pub audio_available: bool,
    pub audio_muted: bool,
    pub display_modes: Vec<RdDisplayModes>,
    /// The host's refusal of the latest display mode request, if it refused.
    pub display_mode_error: Option<String>,
    /// Remote host OS (`"macos"`, `"windows"`, `"linux"`), if known from handshake.
    #[serde(default)]
    pub host_os: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RdStreamOptions {
    pub display_index: Option<u8>,
    pub scale_permille: Option<u16>,
    pub fps: Option<u16>,
    pub bitrate: Option<u32>,
    pub jpeg_quality: Option<u8>,
    pub max_present_fps: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RdSpecialKeyAction {
    CtrlAltDel,
    AltTab,
    CmdTab,
    Meta,
    CmdW,
    CmdT,
    CmdN,
    CtrlW,
    AltF4,
    Escape,
    PrintScreen,
}

pub fn codec_label(codec: StreamCodecPreference) -> &'static str {
    match codec {
        StreamCodecPreference::Auto => "auto",
        StreamCodecPreference::H264 => "h264",
        StreamCodecPreference::Hevc => "hevc",
    }
}

/// Maps a special key toolbar action to an atomic down/up key sequence.
/// `CtrlAltDel` returns `None` because it routes through native Secure Attention (SAS).
pub fn special_key_sequence(action: RdSpecialKeyAction) -> Option<Vec<RdInputEvent>> {
    let key = |code: &str, down: bool| RdInputEvent::Key {
        code: code.to_owned(),
        down,
        modifiers: None,
    };
    let chord = |mods: &[&str], main: &str| {
        let mut events = Vec::with_capacity(mods.len() * 2 + 2);
        for m in mods {
            events.push(key(m, true));
        }
        events.push(key(main, true));
        events.push(key(main, false));
        for m in mods.iter().rev() {
            events.push(key(m, false));
        }
        events
    };
    Some(match action {
        RdSpecialKeyAction::CtrlAltDel => return None,
        RdSpecialKeyAction::AltTab => chord(&["AltLeft"], "Tab"),
        RdSpecialKeyAction::CmdTab => chord(&["MetaLeft"], "Tab"),
        RdSpecialKeyAction::Meta => vec![key("MetaLeft", true), key("MetaLeft", false)],
        RdSpecialKeyAction::CmdW => chord(&["MetaLeft"], "KeyW"),
        RdSpecialKeyAction::CmdT => chord(&["MetaLeft"], "KeyT"),
        RdSpecialKeyAction::CmdN => chord(&["MetaLeft"], "KeyN"),
        RdSpecialKeyAction::CtrlW => chord(&["ControlLeft"], "KeyW"),
        RdSpecialKeyAction::AltF4 => chord(&["AltLeft"], "F4"),
        RdSpecialKeyAction::Escape => vec![key("Escape", true), key("Escape", false)],
        RdSpecialKeyAction::PrintScreen => {
            vec![key("PrintScreen", true), key("PrintScreen", false)]
        }
    })
}

/// `0x01, u32 width, u32 height, u64 frameId` (little endian), then the JPEG bytes.
pub fn encode_video_message(width: u32, height: u32, frame_id: u64, jpeg: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(17 + jpeg.len());
    message.push(FRAME_KIND_VIDEO);
    message.extend_from_slice(&width.to_le_bytes());
    message.extend_from_slice(&height.to_le_bytes());
    message.extend_from_slice(&frame_id.to_le_bytes());
    message.extend_from_slice(jpeg);
    message
}

/// Exactly 9 bytes: `0x07, u32 width, u32 height` (little endian).
pub fn encode_native_presented_frame(width: u32, height: u32) -> Vec<u8> {
    let mut message = Vec::with_capacity(9);
    message.push(FRAME_KIND_NATIVE_PRESENTED);
    message.extend_from_slice(&width.to_le_bytes());
    message.extend_from_slice(&height.to_le_bytes());
    message
}

/// `0x02` then UTF-8 JSON `{"state", "reason"}`.
pub fn encode_status_message(state: &str, reason: Option<&str>) -> Vec<u8> {
    let mut message = vec![FRAME_KIND_STATUS];
    message.extend_from_slice(
        serde_json::json!({ "state": state, "reason": reason })
            .to_string()
            .as_bytes(),
    );
    message
}

/// `0x03` then UTF-8 JSON [`RdSessionMeta`].
pub fn encode_meta_message(meta: &RdSessionMeta) -> Vec<u8> {
    let mut message = vec![FRAME_KIND_META];
    if let Ok(bytes) = serde_json::to_vec(meta) {
        message.extend_from_slice(&bytes);
    }
    message
}

/// `0x04, u32 sampleRate, u16 channels` (little endian), then interleaved f32 LE PCM bytes.
pub fn encode_audio_message(sample_rate: u32, channels: u16, pcm: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(7 + pcm.len());
    message.push(FRAME_KIND_AUDIO);
    message.extend_from_slice(&sample_rate.to_le_bytes());
    message.extend_from_slice(&channels.to_le_bytes());
    message.extend_from_slice(pcm);
    message
}

/// `0x05` then UTF-8 JSON `{"text"}`.
pub fn encode_clipboard_message(text: &str) -> Vec<u8> {
    let mut message = vec![FRAME_KIND_CLIPBOARD];
    message.extend_from_slice(serde_json::json!({ "text": text }).to_string().as_bytes());
    message
}

/// `0x08` then raw PNG bytes of a received remote clipboard image.
pub fn encode_clipboard_image_message(png: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(1 + png.len());
    message.push(FRAME_KIND_CLIPBOARD_IMAGE);
    message.extend_from_slice(png);
    message
}

/// `0x09` then UTF-8 JSON `{"level": "error" | "info", "message": "..."}`.
pub fn encode_notice_message(level: &str, message: &str) -> Vec<u8> {
    let mut frame = vec![FRAME_KIND_NOTICE];
    frame.extend_from_slice(
        serde_json::json!({ "level": level, "message": message })
            .to_string()
            .as_bytes(),
    );
    frame
}

pub fn encode_bridge_frame(channel: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 1);
    frame.push(channel);
    frame.extend_from_slice(payload);
    frame
}

/// `None` for an empty frame, an unknown channel or an oversized TCP chunk.
pub fn decode_bridge_frame(frame: &[u8]) -> Option<(u8, &[u8])> {
    let (&channel, payload) = frame.split_first()?;
    match channel {
        BRIDGE_TCP if payload.len() <= MAX_TCP_CHUNK => Some((BRIDGE_TCP, payload)),
        BRIDGE_UDP => Some((BRIDGE_UDP, payload)),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RdInputEvent {
    MouseMove {
        x: f64,
        y: f64,
    },
    MouseButton {
        button: u8,
        down: bool,
    },
    Wheel {
        dx: f32,
        dy: f32,
        #[serde(default)]
        discrete: bool,
    },
    Key {
        code: String,
        down: bool,
        #[serde(default)]
        modifiers: Option<u16>,
    },
    /// Pointer-locked motion: raw pixel deltas, no absolute position.
    RelativeMove {
        dx: f64,
        dy: f64,
    },
    /// Committed IME / Unicode text expanded into `UnicodeChar` UTF-16 code units.
    UnicodeText {
        text: String,
    },
}

/// Maximum UTF-16 code units expanded per `UnicodeText` chunk.
pub const MAX_UNICODE_TEXT_UNITS: usize = 64;
/// Maximum UTF-16 code units accepted for Unicode text in a single `cmd_rd_input` call.
pub const MAX_UNICODE_TEXT_TOTAL_UNITS: usize = 4096;

/// Splits `text` along valid UTF-8 character boundaries so each slice encodes to at most
/// `max_units` UTF-16 code units without splitting surrogate pairs. Returns empty for
/// empty `text` or `max_units == 0`; if `max_units == 1` and a supplementary character
/// opens a chunk, that character is yielded as its own slice to ensure forward progress.
pub fn split_unicode_text_chunks(text: &str, max_units: usize) -> Vec<&str> {
    if text.is_empty() || max_units == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut units = 0;
    for (idx, ch) in text.char_indices() {
        let ch_units = ch.len_utf16();
        if units > 0 && units + ch_units > max_units {
            chunks.push(&text[start..idx]);
            start = idx;
            units = 0;
        }
        units += ch_units;
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

/// DOM `KeyboardEvent.code` to the macOS virtual key code the protocol carries.
pub fn dom_code_to_key(code: &str) -> Option<u16> {
    use ferryx_rd_proto::extended_keys::*;
    Some(match code {
        "KeyA" => 0,
        "KeyS" => 1,
        "KeyD" => 2,
        "KeyF" => 3,
        "KeyH" => 4,
        "KeyG" => 5,
        "KeyZ" => 6,
        "KeyX" => 7,
        "KeyC" => 8,
        "KeyV" => 9,
        "IntlBackslash" => 10,
        "KeyB" => 11,
        "KeyQ" => 12,
        "KeyW" => 13,
        "KeyE" => 14,
        "KeyR" => 15,
        "KeyY" => 16,
        "KeyT" => 17,
        "Digit1" => 18,
        "Digit2" => 19,
        "Digit3" => 20,
        "Digit4" => 21,
        "Digit6" => 22,
        "Digit5" => 23,
        "Equal" => 24,
        "Digit9" => 25,
        "Digit7" => 26,
        "Minus" => 27,
        "Digit8" => 28,
        "Digit0" => 29,
        "BracketRight" => 30,
        "KeyO" => 31,
        "KeyU" => 32,
        "BracketLeft" => 33,
        "KeyI" => 34,
        "KeyP" => 35,
        "Enter" => 36,
        "KeyL" => 37,
        "KeyJ" => 38,
        "Quote" => 39,
        "KeyK" => 40,
        "Semicolon" => 41,
        "Backslash" => 42,
        "Comma" => 43,
        "Slash" => 44,
        "KeyN" => 45,
        "KeyM" => 46,
        "Period" => 47,
        "Tab" => 48,
        "Space" => 49,
        "Backquote" => 50,
        "Backspace" => 51,
        "Escape" => 53,
        "MetaRight" | "OSRight" => 54,
        "MetaLeft" | "OSLeft" => 55,
        "ShiftLeft" => 56,
        "CapsLock" => 57,
        "AltLeft" => 58,
        "ControlLeft" => 59,
        "ShiftRight" => 60,
        "AltRight" => 61,
        "ControlRight" => 62,
        "F17" => 64,
        "NumpadDecimal" => 65,
        "NumpadMultiply" => 67,
        "NumpadAdd" => 69,
        "NumLock" | "NumpadClear" => 71,
        "AudioVolumeUp" | "VolumeUp" => 72,
        "AudioVolumeDown" | "VolumeDown" => 73,
        "AudioVolumeMute" | "VolumeMute" => 74,
        "NumpadDivide" => 75,
        "NumpadEnter" => 76,
        "NumpadSubtract" => 78,
        "F18" => 79,
        "F19" => 80,
        "NumpadEqual" => 81,
        "Numpad0" => 82,
        "Numpad1" => 83,
        "Numpad2" => 84,
        "Numpad3" => 85,
        "Numpad4" => 86,
        "Numpad5" => 87,
        "Numpad6" => 88,
        "Numpad7" => 89,
        "F20" => 90,
        "Numpad8" => 91,
        "Numpad9" => 92,
        "IntlYen" => 93,
        "IntlRo" => 94,
        "NumpadComma" => 95,
        "F5" => 96,
        "F6" => 97,
        "F7" => 98,
        "F3" => 99,
        "F8" => 100,
        "F9" => 101,
        "NonConvert" => 102,
        "F11" => 103,
        "Convert" | "KanaMode" => 104,
        "F13" => 105,
        "F16" => 106,
        "F14" => 107,
        "F10" => 109,
        "ContextMenu" => 110,
        "F12" => 111,
        "F15" => 113,
        "Insert" | "Help" => 114,
        "Home" => 115,
        "PageUp" => 116,
        "Delete" => 117,
        "F4" => 118,
        "End" => 119,
        "F2" => 120,
        "PageDown" => 121,
        "F1" => 122,
        "ArrowLeft" => 123,
        "ArrowRight" => 124,
        "ArrowDown" => 125,
        "ArrowUp" => 126,
        "F21" => F21,
        "F22" => F22,
        "F23" => F23,
        "F24" => F24,
        "PrintScreen" => PRINT_SCREEN,
        "ScrollLock" => SCROLL_LOCK,
        "Pause" => PAUSE,
        "Lang1" | "HangulMode" => HANGUL,
        "Lang2" | "HanjaMode" => HANJA,
        "MediaPlayPause" => MEDIA_PLAY_PAUSE,
        "MediaTrackNext" => MEDIA_NEXT,
        "MediaTrackPrevious" => MEDIA_PREVIOUS,
        "MediaStop" => MEDIA_STOP,
        "BrowserBack" => BROWSER_BACK,
        "BrowserForward" => BROWSER_FORWARD,
        "BrowserRefresh" => BROWSER_REFRESH,
        "BrowserStop" => BROWSER_STOP,
        "BrowserSearch" => BROWSER_SEARCH,
        "BrowserFavorites" => BROWSER_FAVORITES,
        "BrowserHome" => BROWSER_HOME,
        _ => return None,
    })
}

fn modifier_of(key: u16) -> Option<Modifiers> {
    match key {
        56 | 60 => Some(Modifiers::SHIFT),
        59 | 62 => Some(Modifiers::CONTROL),
        58 | 61 => Some(Modifiers::OPTION),
        55 | 54 => Some(Modifiers::COMMAND),
        _ => None,
    }
}

fn modifier_sibling(key: u16) -> Option<u16> {
    match key {
        56 => Some(60),
        60 => Some(56),
        59 => Some(62),
        62 => Some(59),
        58 => Some(61),
        61 => Some(58),
        55 => Some(54),
        54 => Some(55),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdCtrlRemap {
    None,
    MacToPc,
    PcToMac,
}

fn has_primary_clipboard_modifier(modifiers: Modifiers, host_os: Option<&str>) -> bool {
    match host_os {
        Some("macos") => {
            modifiers.contains(Modifiers::COMMAND) && !modifiers.contains(Modifiers::CONTROL)
        }
        Some("windows" | "linux") => {
            modifiers.contains(Modifiers::CONTROL) && !modifiers.contains(Modifiers::COMMAND)
        }
        _ => modifiers.contains(Modifiers::CONTROL) || modifiers.contains(Modifiers::COMMAND),
    }
}

/// True when `event` is a paste keydown chord (`KeyV` with the remote host's primary modifier).
pub fn is_paste_chord(event: &InputEvent, host_os: Option<&str>) -> bool {
    event.event_type == InputEventType::KeyDown
        && event.key_code == 9
        && has_primary_clipboard_modifier(event.modifiers, host_os)
}

/// True when `event` is a copy (`KeyC`) or cut (`KeyX`) keydown chord for the remote host.
pub fn is_copy_or_cut_chord(event: &InputEvent, host_os: Option<&str>) -> bool {
    event.event_type == InputEventType::KeyDown
        && matches!(event.key_code, 7 | 8)
        && has_primary_clipboard_modifier(event.modifiers, host_os)
}

/// Per-session input state: pointer position, held buttons and modifiers.
#[derive(Debug)]
pub struct InputMapper {
    x: f32,
    y: f32,
    left: bool,
    right: bool,
    caps_lock: bool,
    held_modifiers: BTreeSet<u16>,
    remap_cmd_to_ctrl: bool,
    host_os: Option<&'static str>,
    supports_wheel_unit: bool,
    local_is_macos: bool,
    mirror: ferryx_rd_proto::PointerMirrorDetector,
}

impl Default for InputMapper {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            left: false,
            right: false,
            caps_lock: false,
            held_modifiers: BTreeSet::new(),
            remap_cmd_to_ctrl: false,
            host_os: None,
            supports_wheel_unit: false,
            local_is_macos: cfg!(target_os = "macos"),
            mirror: Default::default(),
        }
    }
}

impl InputMapper {
    pub fn set_remap_cmd_to_ctrl(&mut self, enabled: bool) {
        self.remap_cmd_to_ctrl = enabled;
    }

    pub fn set_host_os(&mut self, host_os: Option<&'static str>) {
        self.host_os = host_os;
    }

    pub fn set_supports_wheel_unit(&mut self, supported: bool) {
        self.supports_wheel_unit = supported;
    }

    #[cfg(test)]
    pub fn set_local_is_macos(&mut self, is_macos: bool) {
        self.local_is_macos = is_macos;
    }

    pub fn pointer_pos(&self) -> (f32, f32) {
        (self.x, self.y)
    }

    fn remap_mode(&self) -> CmdCtrlRemap {
        if !self.remap_cmd_to_ctrl {
            return CmdCtrlRemap::None;
        }
        match (self.local_is_macos, self.host_os) {
            (true, Some("windows" | "linux")) => CmdCtrlRemap::MacToPc,
            (false, Some("macos")) => CmdCtrlRemap::PcToMac,
            _ => CmdCtrlRemap::None,
        }
    }

    fn remap_key_code(&self, key: u16) -> u16 {
        match self.remap_mode() {
            CmdCtrlRemap::None => key,
            // Keep physical ControlLeft/ControlRight as Control so terminal Ctrl+C still works.
            CmdCtrlRemap::MacToPc => match key {
                55 => 59, // MetaLeft -> ControlLeft
                54 => 62, // MetaRight -> ControlRight
                other => other,
            },
            CmdCtrlRemap::PcToMac => match key {
                59 => 55, // ControlLeft -> MetaLeft
                62 => 54, // ControlRight -> MetaRight
                55 => 59, // MetaLeft -> ControlLeft
                54 => 62, // MetaRight -> ControlRight
                other => other,
            },
        }
    }

    fn remap_modifiers(&self, raw: Modifiers) -> Modifiers {
        match self.remap_mode() {
            CmdCtrlRemap::None => raw,
            CmdCtrlRemap::MacToPc => {
                let mut bits = raw.bits() & !Modifiers::COMMAND.bits();
                if raw.contains(Modifiers::COMMAND) {
                    bits |= Modifiers::CONTROL.bits();
                }
                Modifiers::from_bits_retain(bits)
            }
            CmdCtrlRemap::PcToMac => {
                let mut bits =
                    raw.bits() & !(Modifiers::CONTROL.bits() | Modifiers::COMMAND.bits());
                if raw.contains(Modifiers::CONTROL) {
                    bits |= Modifiers::COMMAND.bits();
                }
                if raw.contains(Modifiers::COMMAND) {
                    bits |= Modifiers::CONTROL.bits();
                }
                Modifiers::from_bits_retain(bits)
            }
        }
    }

    fn modifiers(&self) -> Modifiers {
        let mut modifiers = Modifiers::empty();
        for key in &self.held_modifiers {
            if let Some(bit) = modifier_of(*key) {
                modifiers |= bit;
            }
        }
        if self.caps_lock {
            modifiers |= Modifiers::CAPS_LOCK;
        }
        modifiers
    }

    fn event(&self, event_type: InputEventType, key_code: u16, dx: f32, dy: f32) -> InputEvent {
        InputEvent {
            event_type,
            x: self.x,
            y: self.y,
            key_code,
            modifiers: self.modifiers(),
            scroll_dx: dx,
            scroll_dy: dy,
        }
    }

    fn sync_held_modifiers(
        &mut self,
        target: Modifiers,
        skip_bit: Option<Modifiers>,
    ) -> Vec<InputEvent> {
        const SPECS: [(Modifiers, u16, u16); 4] = [
            (Modifiers::SHIFT, 56, 60),
            (Modifiers::CONTROL, 59, 62),
            (Modifiers::OPTION, 58, 61),
            (Modifiers::COMMAND, 55, 54),
        ];
        let mut events = Vec::new();
        for (bit, left_key, right_key) in SPECS {
            if skip_bit == Some(bit) {
                continue;
            }
            let have = self.modifiers().contains(bit);
            let want = target.contains(bit);
            if want && !have {
                self.held_modifiers.insert(left_key);
                events.push(self.event(InputEventType::FlagsChanged, left_key, 0.0, 0.0));
            } else if !want && have {
                let mut released_key = None;
                if self.held_modifiers.remove(&left_key) {
                    released_key = Some(left_key);
                }
                if self.held_modifiers.remove(&right_key) {
                    released_key.get_or_insert(right_key);
                }
                if let Some(key) = released_key {
                    events.push(self.event(InputEventType::FlagsChanged, key, 0.0, 0.0));
                }
            }
        }
        events
    }

    fn map_key_code(
        &mut self,
        raw_key: u16,
        down: bool,
        raw_modifiers: Option<u16>,
        apply_remap: bool,
    ) -> Vec<InputEvent> {
        let key = if apply_remap {
            self.remap_key_code(raw_key)
        } else {
            raw_key
        };
        let target_mods = raw_modifiers.map(|bits| {
            let raw = Modifiers::from_bits_retain(bits);
            if apply_remap {
                self.remap_modifiers(raw)
            } else {
                raw
            }
        });
        if key == 57 {
            // Windows/Linux fire keydown+keyup on every CapsLock press, so keyup carries no
            // transition. macOS fires only keydown when turning CapsLock ON and only keyup
            // (with CAPS_LOCK cleared in modifiers) when turning CapsLock OFF.
            if !down {
                if self.local_is_macos
                    && self.caps_lock
                    && target_mods.is_some_and(|target| !target.contains(Modifiers::CAPS_LOCK))
                {
                    let mut out = target_mods
                        .map(|target| self.sync_held_modifiers(target, None))
                        .unwrap_or_default();
                    self.caps_lock = false;
                    out.push(self.event(InputEventType::FlagsChanged, key, 0.0, 0.0));
                    return out;
                }
                return Vec::new();
            }
            let mut out = target_mods
                .map(|target| self.sync_held_modifiers(target, None))
                .unwrap_or_default();
            self.caps_lock = !self.caps_lock;
            out.push(self.event(InputEventType::FlagsChanged, key, 0.0, 0.0));
            return out;
        }
        if let Some(mod_bit) = modifier_of(key) {
            let mut out = target_mods
                .map(|target| self.sync_held_modifiers(target, Some(mod_bit)))
                .unwrap_or_default();
            let changed = if down {
                self.held_modifiers.insert(key)
            } else if target_mods.is_some_and(|target| target.contains(mod_bit)) {
                // Another physical key still holds this effective modifier bit
                // (for example physical Control held while remapped Meta is released).
                false
            } else {
                let mut removed = self.held_modifiers.remove(&key);
                if target_mods.is_some() {
                    if let Some(sibling) = modifier_sibling(key) {
                        removed |= self.held_modifiers.remove(&sibling);
                    }
                }
                removed
            };
            if changed {
                out.push(self.event(InputEventType::FlagsChanged, key, 0.0, 0.0));
            }
            return out;
        }
        let mut out = target_mods
            .map(|target| self.sync_held_modifiers(target, None))
            .unwrap_or_default();
        let event_type = if down {
            InputEventType::KeyDown
        } else {
            InputEventType::KeyUp
        };
        out.push(self.event(event_type, key, 0.0, 0.0));
        out
    }

    /// Maps a native macOS virtual key code directly (bypassing DOM code string lookup),
    /// applying modifier sync and cross-OS Cmd/Ctrl remapping.
    pub fn map_mac_key(
        &mut self,
        mac_key_code: u16,
        down: bool,
        modifiers_bits: u16,
    ) -> Vec<InputEvent> {
        self.map_key_code(mac_key_code, down, Some(modifiers_bits), true)
    }

    /// Maps a renderer event literally without cross-OS Cmd/Ctrl remapping
    /// (used for toolbar special keys like `Win`/`Meta`, `Alt+Tab`, `Cmd+Tab`).
    pub fn map_literal(&mut self, input: &RdInputEvent) -> Vec<InputEvent> {
        match input {
            RdInputEvent::Key {
                code,
                down,
                modifiers,
            } => dom_code_to_key(code)
                .map(|key| self.map_key_code(key, *down, *modifiers, false))
                .unwrap_or_default(),
            other => self.map_events(other),
        }
    }

    /// Maps one renderer event; unknown keys or buttons and non-finite values map to
    /// nothing. Coordinates are normalized to the remote frame; the protocol's y axis
    /// runs bottom-up, so y is inverted here as every ferryx-rd client does.
    pub fn map(&mut self, input: &RdInputEvent) -> Option<InputEvent> {
        match input {
            RdInputEvent::UnicodeText { text } => text
                .encode_utf16()
                .next()
                .map(|unit| InputEvent::unicode_char(unit, self.x, self.y)),
            other => self.map_events(other).into_iter().last(),
        }
    }

    /// Encodes a single text slice into `UnicodeChar` UTF-16 code-unit events at the
    /// mapper's current pointer position.
    pub fn map_unicode_chunk(&self, chunk: &str) -> Vec<InputEvent> {
        chunk
            .encode_utf16()
            .map(|unit| InputEvent::unicode_char(unit, self.x, self.y))
            .collect()
    }

    /// Maps one renderer event into zero or more protocol events. `Key` events with
    /// `modifiers: Some(...)` emit synthetic `FlagsChanged` transitions before the key
    /// event whenever `held_modifiers` diverged from DOM state. `UnicodeText` expands the
    /// first chunk returned by [`split_unicode_text_chunks`] at [`MAX_UNICODE_TEXT_UNITS`]
    /// so single-call callers never emit an unpaired trailing high surrogate.
    pub fn map_events(&mut self, input: &RdInputEvent) -> Vec<InputEvent> {
        match input {
            RdInputEvent::MouseMove { x, y } => {
                if !x.is_finite() || !y.is_finite() {
                    return Vec::new();
                }
                self.x = x.clamp(0.0, 1.0) as f32;
                self.y = 1.0 - y.clamp(0.0, 1.0) as f32;
                let event_type = if self.left {
                    InputEventType::LeftMouseDragged
                } else if self.right {
                    InputEventType::RightMouseDragged
                } else {
                    InputEventType::MouseMove
                };
                let event = self.event(event_type, 0, 0.0, 0.0);
                if let Some((x, y)) = self.mirror.observe(&event, std::time::Instant::now()) {
                    tracing::warn!(
                        from_x = x,
                        from_y = y,
                        to_x = event.x,
                        to_y = event.y,
                        "remote desktop viewer sent a vertically mirrored pointer"
                    );
                }
                vec![event]
            }
            RdInputEvent::MouseButton { button, down } => {
                let event_type = match (button, down) {
                    (0, true) => InputEventType::LeftMouseDown,
                    (0, false) => InputEventType::LeftMouseUp,
                    (1, true) => InputEventType::MiddleMouseDown,
                    (1, false) => InputEventType::MiddleMouseUp,
                    (2, true) => InputEventType::RightMouseDown,
                    (2, false) => InputEventType::RightMouseUp,
                    _ => return Vec::new(),
                };
                match button {
                    0 => self.left = *down,
                    2 => self.right = *down,
                    _ => {}
                }
                vec![self.event(event_type, 0, 0.0, 0.0)]
            }
            RdInputEvent::Wheel { dx, dy, discrete } => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Vec::new();
                }
                vec![InputEvent::scroll_wheel(
                    self.x,
                    self.y,
                    *dx,
                    *dy,
                    self.modifiers(),
                    *discrete && self.supports_wheel_unit,
                )]
            }
            RdInputEvent::RelativeMove { dx, dy } => {
                // Hosts carry relative deltas in the scroll fields and reject non-finite
                // values; an f64 beyond f32 range would arrive as infinity.
                let (dx, dy) = (*dx as f32, *dy as f32);
                if !dx.is_finite() || !dy.is_finite() {
                    return Vec::new();
                }
                vec![self.event(InputEventType::RelativeMove, 0, dx, dy)]
            }
            RdInputEvent::Key {
                code,
                down,
                modifiers,
            } => dom_code_to_key(code)
                .map(|key| self.map_key_code(key, *down, *modifiers, true))
                .unwrap_or_default(),
            RdInputEvent::UnicodeText { text } => {
                split_unicode_text_chunks(text, MAX_UNICODE_TEXT_UNITS)
                    .first()
                    .map(|chunk| self.map_unicode_chunk(chunk))
                    .unwrap_or_default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_text_expands_hangul_and_surrogate_pairs_and_respects_cap() {
        let mut mapper = InputMapper::default();
        let _ = mapper.map(&RdInputEvent::MouseMove { x: 0.25, y: 0.75 });
        let hangul = mapper.map_events(&RdInputEvent::UnicodeText {
            text: "한글".to_owned(),
        });
        assert_eq!(hangul.len(), 2);
        assert_eq!(hangul[0].event_type, InputEventType::UnicodeChar);
        assert_eq!(hangul[0].key_code, '한' as u16);
        assert_eq!(hangul[1].key_code, '글' as u16);
        assert!((hangul[0].x - 0.25).abs() < 1e-6);
        assert!((hangul[0].y - 0.25).abs() < 1e-6);

        let emoji = mapper.map_events(&RdInputEvent::UnicodeText {
            text: "🚀".to_owned(),
        });
        assert_eq!(emoji.len(), 2);
        assert_eq!(emoji[0].event_type, InputEventType::UnicodeChar);
        assert_eq!(emoji[1].event_type, InputEventType::UnicodeChar);

        let huge = "a".repeat(MAX_UNICODE_TEXT_UNITS + 20);
        assert_eq!(
            mapper
                .map_events(&RdInputEvent::UnicodeText { text: huge })
                .len(),
            MAX_UNICODE_TEXT_UNITS
        );
    }

    #[test]
    fn clipboard_image_message_prefixes_kind_byte_before_png() {
        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 1, 2];
        let encoded = encode_clipboard_image_message(&png);
        assert_eq!(encoded[0], FRAME_KIND_CLIPBOARD_IMAGE);
        assert_eq!(&encoded[1..], &png);
    }

    #[test]
    fn video_message_is_little_endian_header_then_jpeg() {
        let message = encode_video_message(1920, 1080, 0x0102_0304_0506_0708, &[0xFF, 0xD8]);
        assert_eq!(message[0], FRAME_KIND_VIDEO);
        assert_eq!(&message[1..5], &1920_u32.to_le_bytes());
        assert_eq!(&message[5..9], &1080_u32.to_le_bytes());
        assert_eq!(&message[9..17], &0x0102_0304_0506_0708_u64.to_le_bytes());
        assert_eq!(&message[17..], &[0xFF, 0xD8]);
    }

    #[test]
    fn native_presented_message_is_exactly_nine_little_endian_bytes() {
        let message = encode_native_presented_frame(1920, 1080);
        assert_eq!(message.len(), 9);
        assert_eq!(message[0], FRAME_KIND_NATIVE_PRESENTED);
        assert_eq!(FRAME_KIND_NATIVE_PRESENTED, 0x07);
        let width = u32::from_le_bytes(message[1..5].try_into().unwrap());
        let height = u32::from_le_bytes(message[5..9].try_into().unwrap());
        assert_eq!((width, height), (1920, 1080));
        let large = encode_native_presented_frame(u32::MAX, 0x0102_0304);
        assert_eq!(&large[1..5], &[0xFF; 4]);
        assert_eq!(&large[5..9], &[0x04, 0x03, 0x02, 0x01]);
        assert_eq!(FRAME_KIND_CURSOR, 0x06);
    }

    #[test]
    fn relative_move_maps_finite_deltas_and_rejects_non_finite() {
        let parsed: RdInputEvent = serde_json::from_value(
            serde_json::json!({ "kind": "relativeMove", "dx": 3.5, "dy": -2.0 }),
        )
        .unwrap();
        assert_eq!(parsed, RdInputEvent::RelativeMove { dx: 3.5, dy: -2.0 });
        let mut mapper = InputMapper::default();
        mapper.map(&RdInputEvent::MouseMove { x: 0.25, y: 0.75 });
        let moved = mapper.map(&parsed).unwrap();
        assert_eq!(moved.event_type, InputEventType::RelativeMove);
        assert_eq!((moved.scroll_dx, moved.scroll_dy), (3.5, -2.0));
        assert_eq!((moved.x, moved.y), (0.25, 0.25));
        for (dx, dy) in [
            (f64::NAN, 0.0),
            (0.0, f64::NAN),
            (f64::INFINITY, 0.0),
            (0.0, f64::NEG_INFINITY),
            (f64::MAX, 0.0),
        ] {
            assert!(mapper.map(&RdInputEvent::RelativeMove { dx, dy }).is_none());
        }
    }

    #[test]
    fn status_message_carries_state_and_nullable_reason() {
        let message = encode_status_message("ended", None);
        assert_eq!(message[0], FRAME_KIND_STATUS);
        let body: serde_json::Value = serde_json::from_slice(&message[1..]).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "state": "ended", "reason": null })
        );
        let body: serde_json::Value =
            serde_json::from_slice(&encode_status_message("ended", Some("gone"))[1..]).unwrap();
        assert_eq!(body["reason"], "gone");
    }

    #[test]
    fn bridge_frames_round_trip_and_reject_bad_input() {
        let tcp = encode_bridge_frame(BRIDGE_TCP, b"hello");
        assert_eq!(decode_bridge_frame(&tcp), Some((BRIDGE_TCP, &b"hello"[..])));
        let udp = encode_bridge_frame(BRIDGE_UDP, &[1, 2, 3]);
        assert_eq!(
            decode_bridge_frame(&udp),
            Some((BRIDGE_UDP, &[1, 2, 3][..]))
        );
        let largest = encode_bridge_frame(BRIDGE_TCP, &vec![0; MAX_TCP_CHUNK]);
        assert!(decode_bridge_frame(&largest).is_some());
        let oversized = encode_bridge_frame(BRIDGE_TCP, &vec![0; MAX_TCP_CHUNK + 1]);
        assert!(decode_bridge_frame(&oversized).is_none());
        assert!(decode_bridge_frame(&[]).is_none());
        assert!(decode_bridge_frame(&[0x03, 1]).is_none());
    }

    #[test]
    fn input_events_deserialize_from_the_renderer_shape() {
        let events: Vec<RdInputEvent> = serde_json::from_value(serde_json::json!([
            { "kind": "mouseMove", "x": 0.5, "y": 0.25 },
            { "kind": "mouseButton", "button": 2, "down": true },
            { "kind": "wheel", "dx": 0.0, "dy": -3.0 },
            { "kind": "key", "code": "KeyA", "down": false },
        ]))
        .unwrap();
        assert_eq!(events[0], RdInputEvent::MouseMove { x: 0.5, y: 0.25 });
        assert_eq!(
            events[3],
            RdInputEvent::Key {
                code: "KeyA".into(),
                down: false,
                modifiers: None,
            }
        );
    }

    #[test]
    fn pointer_maps_to_normalized_bottom_up_coordinates_and_drags() {
        let mut mapper = InputMapper::default();
        let moved = mapper
            .map(&RdInputEvent::MouseMove { x: 0.25, y: 0.75 })
            .unwrap();
        assert_eq!(moved.event_type, InputEventType::MouseMove);
        assert_eq!((moved.x, moved.y), (0.25, 0.25));
        let down = mapper
            .map(&RdInputEvent::MouseButton {
                button: 0,
                down: true,
            })
            .unwrap();
        assert_eq!(down.event_type, InputEventType::LeftMouseDown);
        assert_eq!((down.x, down.y), (0.25, 0.25));
        let drag = mapper
            .map(&RdInputEvent::MouseMove { x: 2.0, y: -1.0 })
            .unwrap();
        assert_eq!(drag.event_type, InputEventType::LeftMouseDragged);
        assert_eq!((drag.x, drag.y), (1.0, 1.0));
        let middle = mapper
            .map(&RdInputEvent::MouseButton {
                button: 1,
                down: true,
            })
            .unwrap();
        assert_eq!(middle.event_type, InputEventType::MiddleMouseDown);
        assert!(mapper
            .map(&RdInputEvent::MouseButton {
                button: 7,
                down: true
            })
            .is_none());
        assert!(mapper
            .map(&RdInputEvent::MouseMove {
                x: f64::NAN,
                y: 0.0
            })
            .is_none());
    }

    #[test]
    fn wheel_passes_dom_pixel_deltas_through() {
        let mut mapper = InputMapper::default();
        let wheel = mapper
            .map(&RdInputEvent::Wheel {
                dx: 4.0,
                dy: -120.0,
                discrete: false,
            })
            .unwrap();
        assert_eq!(wheel.event_type, InputEventType::ScrollWheel);
        assert_eq!((wheel.scroll_dx, wheel.scroll_dy), (4.0, -120.0));
        assert!(!wheel.is_discrete_wheel());
    }

    #[test]
    fn keys_map_to_mac_codes_with_tracked_modifiers() {
        let mut mapper = InputMapper::default();
        let key = |code: &str, down| RdInputEvent::Key {
            code: code.into(),
            down,
            modifiers: None,
        };
        let shift = mapper.map(&key("ShiftLeft", true)).unwrap();
        assert_eq!(shift.event_type, InputEventType::FlagsChanged);
        assert_eq!(shift.key_code, 56);
        assert!(shift.modifiers.contains(Modifiers::SHIFT));
        assert!(
            mapper.map(&key("ShiftLeft", true)).is_none(),
            "auto-repeat is not a change"
        );
        let a = mapper.map(&key("KeyA", true)).unwrap();
        assert_eq!((a.event_type, a.key_code), (InputEventType::KeyDown, 0));
        assert!(a.modifiers.contains(Modifiers::SHIFT));
        let released = mapper.map(&key("ShiftLeft", false)).unwrap();
        assert!(!released.modifiers.contains(Modifiers::SHIFT));
        let up = mapper.map(&key("KeyA", false)).unwrap();
        assert_eq!(up.event_type, InputEventType::KeyUp);
        assert_eq!(up.modifiers, Modifiers::empty());
        let caps = mapper.map(&key("CapsLock", true)).unwrap();
        assert!(caps.modifiers.contains(Modifiers::CAPS_LOCK));
        assert!(mapper.map(&key("CapsLock", false)).is_none());
        assert!(mapper.map(&key("Unidentified", true)).is_none());
        assert_eq!(dom_code_to_key("ArrowUp"), Some(126));
        assert_eq!(dom_code_to_key("NumpadEnter"), Some(76));
        assert_eq!(
            dom_code_to_key("F24"),
            Some(ferryx_rd_proto::extended_keys::F24)
        );
        assert_eq!(
            dom_code_to_key("PrintScreen"),
            Some(ferryx_rd_proto::extended_keys::PRINT_SCREEN)
        );
        assert_eq!(dom_code_to_key("F13"), Some(105));
    }

    #[test]
    fn meta_audio_and_clipboard_messages_encode_wire_headers() {
        let meta = RdSessionMeta {
            route: "direct".to_owned(),
            route_reason: Some("direct upgraded".to_owned()),
            host_name: "Studio".to_owned(),
            displays: vec![RdDisplayInfo {
                index: 0,
                name: "Display 1".to_owned(),
                width: 2560,
                height: 1440,
                primary: true,
            }],
            active_display: 0,
            supports_stream_options: true,
            width: 2560,
            height: 1440,
            codec: Some("h264".to_owned()),
            target_fps: 60,
            scale_permille: 1000,
            jpeg_quality: 72,
            max_present_fps: 30,
            fps: 29,
            rtt_ms: Some(4.5),
            packet_loss_ratio: Some(0.0),
            clipboard_allowed: true,
            input_allowed: true,
            input_unavailable: false,
            control_owner: Some(RdControlOwner {
                owner_id: "guest".into(),
                is_you: true,
            }),
            audio_available: true,
            audio_muted: false,
            display_modes: vec![RdDisplayModes {
                display_index: 0,
                custom_allowed: false,
                changed: true,
                current: RdDisplayMode {
                    width: 1920,
                    height: 1080,
                    logical_width: 1920,
                    logical_height: 1080,
                    refresh_millihertz: 60_000,
                },
                modes: vec![],
            }],
            display_mode_error: None,
            host_os: Some("macos".to_owned()),
        };
        let encoded_meta = encode_meta_message(&meta);
        assert_eq!(encoded_meta[0], FRAME_KIND_META);
        let json: serde_json::Value = serde_json::from_slice(&encoded_meta[1..]).unwrap();
        assert_eq!(json["routeReason"], "direct upgraded");
        let decoded: RdSessionMeta = serde_json::from_slice(&encoded_meta[1..]).expect("meta json");
        assert_eq!(decoded, meta);

        let pcm = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let encoded_audio = encode_audio_message(48_000, 2, &pcm);
        assert_eq!(encoded_audio[0], FRAME_KIND_AUDIO);
        assert_eq!(
            u32::from_le_bytes(encoded_audio[1..5].try_into().unwrap()),
            48_000
        );
        assert_eq!(
            u16::from_le_bytes(encoded_audio[5..7].try_into().unwrap()),
            2
        );
        assert_eq!(&encoded_audio[7..], &pcm);

        let encoded_clip = encode_clipboard_message("hello remote");
        assert_eq!(encoded_clip[0], FRAME_KIND_CLIPBOARD);
        let clip_json: serde_json::Value =
            serde_json::from_slice(&encoded_clip[1..]).expect("clipboard json");
        assert_eq!(clip_json["text"], "hello remote");
    }

    #[test]
    fn special_key_sequences_keep_ctrl_alt_del_native_and_balance_chords() {
        assert!(special_key_sequence(RdSpecialKeyAction::CtrlAltDel).is_none());
        let mut mapper = InputMapper::default();
        for action in [
            RdSpecialKeyAction::AltTab,
            RdSpecialKeyAction::CmdTab,
            RdSpecialKeyAction::Meta,
            RdSpecialKeyAction::CmdW,
            RdSpecialKeyAction::CmdT,
            RdSpecialKeyAction::CmdN,
            RdSpecialKeyAction::CtrlW,
            RdSpecialKeyAction::AltF4,
            RdSpecialKeyAction::Escape,
            RdSpecialKeyAction::PrintScreen,
        ] {
            let seq = special_key_sequence(action).expect("key sequence");
            assert!(seq.len() >= 2);
            let mapped: Vec<_> = seq.iter().filter_map(|ev| mapper.map(ev)).collect();
            assert_eq!(
                mapped.len(),
                seq.len(),
                "all events for {action:?} must map"
            );
            assert_eq!(
                mapped.last().unwrap().modifiers,
                Modifiers::empty(),
                "modifiers must be clean after {action:?}"
            );
        }
        assert_eq!(
            serde_json::from_str::<RdSpecialKeyAction>("\"cmdT\"").unwrap(),
            RdSpecialKeyAction::CmdT
        );
        assert_eq!(
            serde_json::from_str::<RdSpecialKeyAction>("\"cmdN\"").unwrap(),
            RdSpecialKeyAction::CmdN
        );
        assert_eq!(
            special_key_sequence(RdSpecialKeyAction::CmdT).unwrap(),
            vec![
                RdInputEvent::Key {
                    code: "MetaLeft".to_owned(),
                    down: true,
                    modifiers: None
                },
                RdInputEvent::Key {
                    code: "KeyT".to_owned(),
                    down: true,
                    modifiers: None
                },
                RdInputEvent::Key {
                    code: "KeyT".to_owned(),
                    down: false,
                    modifiers: None
                },
                RdInputEvent::Key {
                    code: "MetaLeft".to_owned(),
                    down: false,
                    modifiers: None
                },
            ]
        );
        assert_eq!(
            special_key_sequence(RdSpecialKeyAction::CmdN).unwrap(),
            vec![
                RdInputEvent::Key {
                    code: "MetaLeft".to_owned(),
                    down: true,
                    modifiers: None
                },
                RdInputEvent::Key {
                    code: "KeyN".to_owned(),
                    down: true,
                    modifiers: None
                },
                RdInputEvent::Key {
                    code: "KeyN".to_owned(),
                    down: false,
                    modifiers: None
                },
                RdInputEvent::Key {
                    code: "MetaLeft".to_owned(),
                    down: false,
                    modifiers: None
                },
            ]
        );
    }

    #[test]
    fn split_unicode_text_chunks_preserves_char_and_surrogate_boundaries() {
        assert!(split_unicode_text_chunks("", MAX_UNICODE_TEXT_UNITS).is_empty());
        assert!(split_unicode_text_chunks("abc", 0).is_empty());
        assert_eq!(split_unicode_text_chunks("🚀x", 1), vec!["🚀", "x"]);

        let hangul = "한".repeat(MAX_UNICODE_TEXT_UNITS + 5);
        let hangul_chunks = split_unicode_text_chunks(&hangul, MAX_UNICODE_TEXT_UNITS);
        assert_eq!(hangul_chunks.len(), 2);
        assert_eq!(
            hangul_chunks[0].encode_utf16().count(),
            MAX_UNICODE_TEXT_UNITS
        );
        assert_eq!(hangul_chunks[1].encode_utf16().count(), 5);
        assert_eq!(hangul_chunks.concat(), hangul);

        let prefix = "a".repeat(MAX_UNICODE_TEXT_UNITS - 1);
        let straddle = format!("{prefix}🚀z");
        let chunks = split_unicode_text_chunks(&straddle, MAX_UNICODE_TEXT_UNITS);
        assert_eq!(chunks, vec![prefix.as_str(), "🚀z"]);
        assert!(chunks
            .iter()
            .all(|c| c.encode_utf16().count() <= MAX_UNICODE_TEXT_UNITS));
        assert_eq!(chunks.concat(), straddle);
    }

    #[test]
    fn input_mapper_unicode_text_does_not_split_surrogate_pair_at_chunk_limit() {
        let mut mapper = InputMapper::default();
        let straddle = format!("{}🚀z", "a".repeat(MAX_UNICODE_TEXT_UNITS - 1));
        let mapped = mapper.map_events(&RdInputEvent::UnicodeText { text: straddle });
        assert_eq!(mapped.len(), MAX_UNICODE_TEXT_UNITS - 1);
        let units: Vec<u16> = mapped.into_iter().map(|ev| ev.key_code).collect();
        assert_eq!(
            String::from_utf16(&units).unwrap(),
            "a".repeat(MAX_UNICODE_TEXT_UNITS - 1)
        );

        let huge = "a".repeat(MAX_UNICODE_TEXT_UNITS + 20);
        assert_eq!(
            mapper
                .map_events(&RdInputEvent::UnicodeText { text: huge })
                .len(),
            MAX_UNICODE_TEXT_UNITS
        );
    }

    #[test]
    fn max_clipboard_bytes_matches_protocol_limit() {
        assert_eq!(
            MAX_CLIPBOARD_BYTES,
            ferryx_rd_proto::MAX_CLIPBOARD_TEXT_BYTES
        );
        assert_eq!(MAX_CLIPBOARD_BYTES, 4096);
    }

    #[test]
    fn dom_modifier_sync_emits_synthetic_flags_changed_before_key() {
        let mut mapper = InputMapper::default();
        // Shift was pressed before focus entered canvas: mapper missed ShiftLeft down.
        let events = mapper.map_events(&RdInputEvent::Key {
            code: "KeyA".into(),
            down: true,
            modifiers: Some(Modifiers::SHIFT.bits()),
        });
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, InputEventType::FlagsChanged);
        assert_eq!(events[0].key_code, 56);
        assert!(events[0].modifiers.contains(Modifiers::SHIFT));
        assert_eq!(events[1].event_type, InputEventType::KeyDown);
        assert_eq!(events[1].key_code, 0);
        assert!(events[1].modifiers.contains(Modifiers::SHIFT));

        // Shift was released while unfocused: mapper still thought Shift was held.
        let events = mapper.map_events(&RdInputEvent::Key {
            code: "KeyB".into(),
            down: true,
            modifiers: Some(0),
        });
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, InputEventType::FlagsChanged);
        assert_eq!(events[0].key_code, 56);
        assert!(!events[0].modifiers.contains(Modifiers::SHIFT));
        assert_eq!(events[1].event_type, InputEventType::KeyDown);
        assert_eq!(events[1].key_code, 11);
        assert_eq!(events[1].modifiers, Modifiers::empty());
    }

    #[test]
    fn cross_os_cmd_ctrl_remap_handles_macos_to_pc_and_pc_to_macos() {
        // macOS client -> Windows host: Meta maps to Control, physical Control stays Control.
        let mut mac_to_win = InputMapper::default();
        mac_to_win.set_local_is_macos(true);
        mac_to_win.set_host_os(Some("windows"));
        mac_to_win.set_remap_cmd_to_ctrl(true);

        let meta_down = mac_to_win.map_events(&RdInputEvent::Key {
            code: "MetaLeft".into(),
            down: true,
            modifiers: Some(Modifiers::COMMAND.bits()),
        });
        assert_eq!(meta_down.len(), 1);
        assert_eq!(meta_down[0].event_type, InputEventType::FlagsChanged);
        assert_eq!(meta_down[0].key_code, 59); // ControlLeft
        assert!(meta_down[0].modifiers.contains(Modifiers::CONTROL));
        assert!(!meta_down[0].modifiers.contains(Modifiers::COMMAND));

        let v_down = mac_to_win.map_events(&RdInputEvent::Key {
            code: "KeyV".into(),
            down: true,
            modifiers: Some(Modifiers::COMMAND.bits()),
        });
        assert_eq!(v_down.len(), 1);
        assert_eq!(v_down[0].event_type, InputEventType::KeyDown);
        assert_eq!(v_down[0].key_code, 9);
        assert!(v_down[0].modifiers.contains(Modifiers::CONTROL));
        assert!(!v_down[0].modifiers.contains(Modifiers::COMMAND));
        assert!(is_paste_chord(&v_down[0], Some("windows")));

        // Release MetaLeft, then test physical ControlLeft stays Control (terminal Ctrl+C).
        let _ = mac_to_win.map_events(&RdInputEvent::Key {
            code: "MetaLeft".into(),
            down: false,
            modifiers: Some(0),
        });
        let ctrl_down = mac_to_win.map_events(&RdInputEvent::Key {
            code: "ControlLeft".into(),
            down: true,
            modifiers: Some(Modifiers::CONTROL.bits()),
        });
        assert_eq!(ctrl_down.len(), 1);
        assert_eq!(ctrl_down[0].key_code, 59);
        assert!(ctrl_down[0].modifiers.contains(Modifiers::CONTROL));

        // Literal special-key mapping bypasses remapping so toolbar Meta stays MetaLeft.
        let _ = mac_to_win.map_events(&RdInputEvent::Key {
            code: "ControlLeft".into(),
            down: false,
            modifiers: Some(0),
        });
        let literal = mac_to_win.map_literal(&RdInputEvent::Key {
            code: "MetaLeft".into(),
            down: true,
            modifiers: None,
        });
        assert_eq!(literal.len(), 1);
        assert_eq!(literal[0].key_code, 55);
        assert!(literal[0].modifiers.contains(Modifiers::COMMAND));

        // Windows/Linux client -> macOS host: Control <-> Meta swapped both ways.
        let mut pc_to_mac = InputMapper::default();
        pc_to_mac.set_local_is_macos(false);
        pc_to_mac.set_host_os(Some("macos"));
        pc_to_mac.set_remap_cmd_to_ctrl(true);

        let ctrl_as_cmd = pc_to_mac.map_events(&RdInputEvent::Key {
            code: "ControlLeft".into(),
            down: true,
            modifiers: Some(Modifiers::CONTROL.bits()),
        });
        assert_eq!(ctrl_as_cmd.len(), 1);
        assert_eq!(ctrl_as_cmd[0].key_code, 55); // MetaLeft
        assert!(ctrl_as_cmd[0].modifiers.contains(Modifiers::COMMAND));
        assert!(!ctrl_as_cmd[0].modifiers.contains(Modifiers::CONTROL));

        let c_down = pc_to_mac.map_events(&RdInputEvent::Key {
            code: "KeyC".into(),
            down: true,
            modifiers: Some(Modifiers::CONTROL.bits()),
        });
        assert_eq!(c_down.len(), 1);
        assert!(c_down[0].modifiers.contains(Modifiers::COMMAND));
        assert!(is_copy_or_cut_chord(&c_down[0], Some("macos")));

        let _ = pc_to_mac.map_events(&RdInputEvent::Key {
            code: "ControlLeft".into(),
            down: false,
            modifiers: Some(0),
        });
        let meta_as_ctrl = pc_to_mac.map_events(&RdInputEvent::Key {
            code: "MetaRight".into(),
            down: true,
            modifiers: Some(Modifiers::COMMAND.bits()),
        });
        assert_eq!(meta_as_ctrl.len(), 1);
        assert_eq!(meta_as_ctrl[0].key_code, 62); // ControlRight
        assert!(meta_as_ctrl[0].modifiers.contains(Modifiers::CONTROL));
    }

    #[test]
    fn extended_dom_codes_and_wheel_units_and_notice_frame_encode() {
        assert_eq!(dom_code_to_key("OSLeft"), Some(55));
        assert_eq!(dom_code_to_key("OSRight"), Some(54));
        assert_eq!(
            dom_code_to_key("HangulMode"),
            Some(ferryx_rd_proto::extended_keys::HANGUL)
        );
        assert_eq!(
            dom_code_to_key("HanjaMode"),
            Some(ferryx_rd_proto::extended_keys::HANJA)
        );
        assert_eq!(dom_code_to_key("IntlYen"), Some(93));
        assert_eq!(dom_code_to_key("IntlRo"), Some(94));
        assert_eq!(dom_code_to_key("NumpadComma"), Some(95));
        assert_eq!(dom_code_to_key("NonConvert"), Some(102));
        assert_eq!(dom_code_to_key("Convert"), Some(104));
        assert_eq!(dom_code_to_key("KanaMode"), Some(104));
        assert_eq!(dom_code_to_key("Help"), Some(114));
        assert_eq!(dom_code_to_key("NumpadClear"), Some(71));
        assert_eq!(dom_code_to_key("VolumeUp"), Some(72));
        assert_eq!(dom_code_to_key("VolumeDown"), Some(73));
        assert_eq!(dom_code_to_key("VolumeMute"), Some(74));

        // macOS CapsLock OFF arrives as keyup with CAPS_LOCK cleared; Windows/Linux must not
        // double-toggle on keyup.
        let mut mac_caps = InputMapper::default();
        mac_caps.set_local_is_macos(true);
        let on = mac_caps.map_events(&RdInputEvent::Key {
            code: "CapsLock".into(),
            down: true,
            modifiers: Some(Modifiers::CAPS_LOCK.bits()),
        });
        assert_eq!(on.len(), 1);
        assert_eq!(on[0].event_type, InputEventType::FlagsChanged);
        assert_eq!(on[0].key_code, 57);
        assert!(on[0].modifiers.contains(Modifiers::CAPS_LOCK));

        // If a runtime also emits keyup while CAPS_LOCK is still active, ignore it.
        assert!(mac_caps
            .map_events(&RdInputEvent::Key {
                code: "CapsLock".into(),
                down: false,
                modifiers: Some(Modifiers::CAPS_LOCK.bits()),
            })
            .is_empty());

        // macOS CapsLock OFF emits FlagsChanged(57) with CAPS_LOCK cleared.
        let off = mac_caps.map_events(&RdInputEvent::Key {
            code: "CapsLock".into(),
            down: false,
            modifiers: Some(0),
        });
        assert_eq!(off.len(), 1);
        assert_eq!(off[0].event_type, InputEventType::FlagsChanged);
        assert_eq!(off[0].key_code, 57);
        assert!(!off[0].modifiers.contains(Modifiers::CAPS_LOCK));

        let mut pc_caps = InputMapper::default();
        pc_caps.set_local_is_macos(false);
        let _ = pc_caps.map_events(&RdInputEvent::Key {
            code: "CapsLock".into(),
            down: true,
            modifiers: Some(Modifiers::CAPS_LOCK.bits()),
        });
        assert!(pc_caps
            .map_events(&RdInputEvent::Key {
                code: "CapsLock".into(),
                down: false,
                modifiers: Some(0),
            })
            .is_empty());

        let mut mapper = InputMapper::default();
        // Legacy peer (supports_wheel_unit == false) always emits pixel wheel unit.
        let legacy_wheel = mapper
            .map(&RdInputEvent::Wheel {
                dx: 0.0,
                dy: -120.0,
                discrete: true,
            })
            .unwrap();
        assert!(!legacy_wheel.is_discrete_wheel());

        // Modern peer (supports_wheel_unit == true) preserves discrete vs pixel flag.
        mapper.set_supports_wheel_unit(true);
        let discrete = mapper
            .map(&RdInputEvent::Wheel {
                dx: 0.0,
                dy: -120.0,
                discrete: true,
            })
            .unwrap();
        assert!(discrete.is_discrete_wheel());
        let pixel = mapper
            .map(&RdInputEvent::Wheel {
                dx: 2.5,
                dy: -12.0,
                discrete: false,
            })
            .unwrap();
        assert!(!pixel.is_discrete_wheel());

        let notice = encode_notice_message("error", "Clipboard exceeds 4 KiB limit");
        assert_eq!(notice[0], FRAME_KIND_NOTICE);
        let parsed: serde_json::Value = serde_json::from_slice(&notice[1..]).unwrap();
        assert_eq!(parsed["level"], "error");
        assert_eq!(parsed["message"], "Clipboard exceeds 4 KiB limit");
    }
}
