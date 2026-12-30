use std::ops::{BitOr, BitOrAssign};

/// MahoRD extended key codes in the existing u16 key_code field. The range
/// 0x0100..=0x0113 does not overlap Apple virtual key codes. Hosts without a
/// platform equivalent must ignore these values, never truncate to an Apple key.
pub mod extended_keys {
    pub const MEDIA_PLAY_PAUSE: u16 = 0x0100;
    pub const MEDIA_NEXT: u16 = 0x0101;
    pub const MEDIA_PREVIOUS: u16 = 0x0102;
    pub const MEDIA_STOP: u16 = 0x0103;
    pub const BROWSER_BACK: u16 = 0x0104;
    pub const BROWSER_FORWARD: u16 = 0x0105;
    pub const BROWSER_REFRESH: u16 = 0x0106;
    pub const BROWSER_STOP: u16 = 0x0107;
    pub const BROWSER_SEARCH: u16 = 0x0108;
    pub const BROWSER_FAVORITES: u16 = 0x0109;
    pub const BROWSER_HOME: u16 = 0x010a;
    pub const F21: u16 = 0x010b;
    pub const F22: u16 = 0x010c;
    pub const F23: u16 = 0x010d;
    pub const F24: u16 = 0x010e;
    pub const PRINT_SCREEN: u16 = 0x010f;
    pub const SCROLL_LOCK: u16 = 0x0110;
    pub const PAUSE: u16 = 0x0111;
    /// Korean Han/Eng toggle (DOM `Lang1`).
    pub const HANGUL: u16 = 0x0112;
    /// Korean Hanja conversion (DOM `Lang2`).
    pub const HANJA: u16 = 0x0113;
    /// Last assigned extended code, for hosts that register a key range.
    pub const LAST: u16 = HANJA;
}

use crate::{
    codec::{push_f32, push_u16, Decoder},
    CodecError, WireCodec,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InputEventType {
    MouseMove = 0,
    LeftMouseDown = 1,
    LeftMouseUp = 2,
    RightMouseDown = 3,
    RightMouseUp = 4,
    ScrollWheel = 5,
    KeyDown = 6,
    KeyUp = 7,
    FlagsChanged = 8,
    LeftMouseDragged = 9,
    RightMouseDragged = 10,
    MiddleMouseDown = 11,
    MiddleMouseUp = 12,
    Reset = 13,
    RelativeMove = 14,
    GamepadAxis = 15,
    GamepadButtonDown = 16,
    GamepadButtonUp = 17,
    PenMove = 18,
    PenDown = 19,
    PenUp = 20,
    UnicodeChar = 21,
}

impl InputEventType {
    pub const ALL: [Self; 22] = [
        Self::MouseMove,
        Self::LeftMouseDown,
        Self::LeftMouseUp,
        Self::RightMouseDown,
        Self::RightMouseUp,
        Self::ScrollWheel,
        Self::KeyDown,
        Self::KeyUp,
        Self::FlagsChanged,
        Self::LeftMouseDragged,
        Self::RightMouseDragged,
        Self::MiddleMouseDown,
        Self::MiddleMouseUp,
        Self::Reset,
        Self::RelativeMove,
        Self::GamepadAxis,
        Self::GamepadButtonDown,
        Self::GamepadButtonUp,
        Self::PenMove,
        Self::PenDown,
        Self::PenUp,
        Self::UnicodeChar,
    ];
}

impl TryFrom<u8> for InputEventType {
    type Error = CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::MouseMove),
            1 => Ok(Self::LeftMouseDown),
            2 => Ok(Self::LeftMouseUp),
            3 => Ok(Self::RightMouseDown),
            4 => Ok(Self::RightMouseUp),
            5 => Ok(Self::ScrollWheel),
            6 => Ok(Self::KeyDown),
            7 => Ok(Self::KeyUp),
            8 => Ok(Self::FlagsChanged),
            9 => Ok(Self::LeftMouseDragged),
            10 => Ok(Self::RightMouseDragged),
            11 => Ok(Self::MiddleMouseDown),
            12 => Ok(Self::MiddleMouseUp),
            13 => Ok(Self::Reset),
            14 => Ok(Self::RelativeMove),
            15 => Ok(Self::GamepadAxis),
            16 => Ok(Self::GamepadButtonDown),
            17 => Ok(Self::GamepadButtonUp),
            18 => Ok(Self::PenMove),
            19 => Ok(Self::PenDown),
            20 => Ok(Self::PenUp),
            21 => Ok(Self::UnicodeChar),
            unknown => Err(CodecError::UnknownInputEventType(unknown)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers(u16);

impl Modifiers {
    pub const SHIFT: Self = Self(1 << 0);
    pub const CONTROL: Self = Self(1 << 1);
    pub const OPTION: Self = Self(1 << 2);
    pub const COMMAND: Self = Self(1 << 3);
    pub const CAPS_LOCK: Self = Self(1 << 4);

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn from_bits_retain(bits: u16) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u16 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for Modifiers {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputEvent {
    pub event_type: InputEventType,
    pub x: f32,
    pub y: f32,
    pub key_code: u16,
    pub modifiers: Modifiers,
    pub scroll_dx: f32,
    pub scroll_dy: f32,
}

/// Scroll wheel unit encoded in `InputEvent::key_code` for `InputEventType::ScrollWheel`
/// when `Capabilities::WHEEL_UNIT` is negotiated. Legacy peers leave `key_code == 0`.
pub const WHEEL_UNIT_PIXEL: u16 = 0;
pub const WHEEL_UNIT_DISCRETE: u16 = 1;

impl InputEvent {
    pub const SIZE: usize = 21;

    pub fn scroll_wheel(
        x: f32,
        y: f32,
        scroll_dx: f32,
        scroll_dy: f32,
        modifiers: Modifiers,
        discrete: bool,
    ) -> Self {
        Self {
            event_type: InputEventType::ScrollWheel,
            x,
            y,
            key_code: if discrete {
                WHEEL_UNIT_DISCRETE
            } else {
                WHEEL_UNIT_PIXEL
            },
            modifiers,
            scroll_dx,
            scroll_dy,
        }
    }

    pub const fn is_discrete_wheel(&self) -> bool {
        matches!(self.event_type, InputEventType::ScrollWheel)
            && self.key_code == WHEEL_UNIT_DISCRETE
    }

    pub fn unicode_char(code_unit: u16, x: f32, y: f32) -> Self {
        Self {
            event_type: InputEventType::UnicodeChar,
            key_code: code_unit,
            modifiers: Modifiers::empty(),
            x,
            y,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        }
    }

    pub fn pen_move(x: f32, y: f32, pressure: f32, tilt_x: f32, tilt_y: f32) -> Self {
        Self {
            event_type: InputEventType::PenMove,
            x,
            y,
            key_code: (tilt_y.clamp(-90.0, 90.0) as i16) as u16,
            modifiers: Modifiers::empty(),
            scroll_dx: pressure.clamp(0.0, 1.0),
            scroll_dy: tilt_x.clamp(-90.0, 90.0),
        }
    }

    pub fn pen_down(x: f32, y: f32, pressure: f32, tilt_x: f32, tilt_y: f32) -> Self {
        Self {
            event_type: InputEventType::PenDown,
            x,
            y,
            key_code: (tilt_y.clamp(-90.0, 90.0) as i16) as u16,
            modifiers: Modifiers::empty(),
            scroll_dx: pressure.clamp(0.0, 1.0),
            scroll_dy: tilt_x.clamp(-90.0, 90.0),
        }
    }

    pub fn pen_up(x: f32, y: f32) -> Self {
        Self {
            event_type: InputEventType::PenUp,
            x,
            y,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        }
    }

    pub fn gamepad_axis(gamepad_id: u8, axis_id: u8, x: f32, y: f32) -> Self {
        let code = ((gamepad_id as u16) << 8) | (axis_id as u16);
        Self {
            event_type: InputEventType::GamepadAxis,
            x,
            y,
            key_code: code,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        }
    }

    pub fn gamepad_button(gamepad_id: u8, button_id: u8, pressed: bool) -> Self {
        let code = ((gamepad_id as u16) << 8) | (button_id as u16);
        let event_type = if pressed {
            InputEventType::GamepadButtonDown
        } else {
            InputEventType::GamepadButtonUp
        };
        Self {
            event_type,
            x: 0.0,
            y: 0.0,
            key_code: code,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        }
    }
    /// Encodes this input event directly into `out`, avoiding an intermediate heap allocation.
    pub fn encode_into(&self, out: &mut Vec<u8>) -> Result<(), CodecError> {
        out.reserve(Self::SIZE);
        out.push(self.event_type as u8);
        push_f32(out, self.x);
        push_f32(out, self.y);
        push_u16(out, self.key_code);
        push_u16(out, self.modifiers.bits());
        push_f32(out, self.scroll_dx);
        push_f32(out, self.scroll_dy);
        Ok(())
    }
}

impl WireCodec for InputEvent {
    fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut output = Vec::with_capacity(Self::SIZE);
        self.encode_into(&mut output)?;
        Ok(output)
    }

    fn decode(input: &[u8]) -> Result<Self, CodecError> {
        let mut decoder = Decoder::new(input);
        let event_type = InputEventType::try_from(decoder.u8("input event type")?)?;
        let x = decoder.f32("input x")?;
        let y = decoder.f32("input y")?;
        let key_code = decoder.u16("input key code")?;
        let modifiers = Modifiers::from_bits_retain(decoder.u16("input modifiers")?);
        let scroll_dx = decoder.f32("input scroll dx")?;
        let scroll_dy = decoder.f32("input scroll dy")?;
        decoder.finish("input event")?;
        Ok(Self {
            event_type,
            x,
            y,
            key_code,
            modifiers,
            scroll_dx,
            scroll_dy,
        })
    }
}

/// Normalizes bottom-left-origin client coordinates for the host wire format.
pub fn normalize_client_coordinates(
    local_x: f32,
    local_y: f32,
    view_width: f32,
    view_height: f32,
) -> (f32, f32) {
    let x = (local_x / view_width).clamp(0.0, 1.0);
    let y = 1.0 - (local_y / view_height).clamp(0.0, 1.0);
    (x, y)
}

/// Spots a pointer that jumps to its vertical mirror image between two events.
/// Diagnostic only: comparing the viewer's and the host's reports tells which side flipped.
#[derive(Debug, Default)]
pub struct PointerMirrorDetector {
    last: Option<(f32, f32, std::time::Instant)>,
}

impl PointerMirrorDetector {
    /// Returns the previous position when `event` mirrors it.
    pub fn observe(&mut self, event: &InputEvent, now: std::time::Instant) -> Option<(f32, f32)> {
        if !matches!(
            event.event_type,
            InputEventType::MouseMove
                | InputEventType::LeftMouseDragged
                | InputEventType::RightMouseDragged
                | InputEventType::LeftMouseDown
                | InputEventType::LeftMouseUp
                | InputEventType::RightMouseDown
                | InputEventType::RightMouseUp
        ) {
            return None;
        }
        let (x, y, at) = self.last.replace((event.x, event.y, now))?;
        let mirrored = now.saturating_duration_since(at) <= std::time::Duration::from_millis(100)
            && (event.x - x).abs() < 0.02
            && (event.y - (1.0 - y)).abs() < 0.02
            && (event.y - y).abs() > 0.2;
        mirrored.then_some((x, y))
    }
}

/// Maps normalized wire coordinates into host logical pixels.
pub fn map_to_host_pixels(
    normalized_x: f32,
    normalized_y: f32,
    host_width: f32,
    host_height: f32,
) -> (f32, f32) {
    (normalized_x * host_width, normalized_y * host_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_detector_reports_only_a_vertical_flip() {
        let now = std::time::Instant::now();
        let at = |x, y| InputEvent {
            event_type: InputEventType::MouseMove,
            ..InputEvent::unicode_char(0, x, y)
        };
        let mut detector = PointerMirrorDetector::default();
        assert_eq!(detector.observe(&at(0.4, 0.9), now), None);
        assert_eq!(detector.observe(&at(0.4, 0.88), now), None);
        assert_eq!(detector.observe(&at(0.4, 0.12), now), Some((0.4, 0.88)));
        assert_eq!(detector.observe(&at(0.8, 0.88), now), None);
    }

    #[test]
    fn encodes_and_decodes_unicode_char_event() {
        let event = InputEvent::unicode_char(0x0041, 0.5, 0.75);
        assert_eq!(event.event_type, InputEventType::UnicodeChar);
        assert_eq!(event.key_code, 0x0041);
        assert_eq!(event.x, 0.5);
        assert_eq!(event.y, 0.75);
        assert_eq!(event.modifiers, Modifiers::empty());

        let encoded = event.encode().unwrap();
        let decoded = InputEvent::decode(&encoded).unwrap();
        assert_eq!(decoded, event);
    }

    #[test]
    fn encodes_and_decodes_scroll_wheel_units_within_fixed_size() {
        let discrete = InputEvent::scroll_wheel(0.25, 0.75, 0.0, 120.0, Modifiers::CONTROL, true);
        assert!(discrete.is_discrete_wheel());
        let encoded = discrete.encode().unwrap();
        assert_eq!(encoded.len(), InputEvent::SIZE);
        let decoded = InputEvent::decode(&encoded).unwrap();
        assert_eq!(decoded, discrete);
        assert!(decoded.is_discrete_wheel());

        let pixel = InputEvent::scroll_wheel(0.25, 0.75, -4.5, 12.0, Modifiers::empty(), false);
        assert!(!pixel.is_discrete_wheel());
        assert_eq!(InputEvent::decode(&pixel.encode().unwrap()).unwrap(), pixel);
    }

    #[test]
    fn encode_into_matches_encode_byte_for_byte_across_all_event_types() {
        let mut combined = Vec::with_capacity(4 + InputEventType::ALL.len() * InputEvent::SIZE);
        combined.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        let initial_cap = combined.capacity();
        for (i, &event_type) in InputEventType::ALL.iter().enumerate() {
            let event = InputEvent {
                event_type,
                x: (i as f32) * 0.04,
                y: 1.0 - (i as f32) * 0.03,
                key_code: (i as u16) * 7,
                modifiers: Modifiers::from_bits_retain((i as u16) & 0x1F),
                scroll_dx: -1.5 * (i as f32),
                scroll_dy: 2.25 * (i as f32),
            };
            let start = combined.len();
            event.encode_into(&mut combined).unwrap();
            let standalone = event.encode().unwrap();
            assert_eq!(&combined[start..], standalone.as_slice());
            assert_eq!(InputEvent::decode(&combined[start..]).unwrap(), event);
        }
        assert_eq!(&combined[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(combined.capacity(), initial_cap);
    }
}
