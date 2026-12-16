use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Instant;

use crate::modifier_keys::{is_modifier_key, KeyAction, ModifierKeys};
use ferryx_rd_proto::{map_to_host_pixels, InputEvent, InputEventType, Modifiers};
use thiserror::Error;

/// Only keyboard-class events are throttled. Pointer motion is never dropped:
/// each event is synchronous, so there is no queue to coalesce, and a cap would
/// turn a 240 Hz pointer or a >200 Hz mouse into visible stutter.
const MAX_EVENTS_PER_SECOND: f64 = 200.0;
const BURST_CAPACITY: f64 = 400.0;
/// Relative moves trust the injector's own cursor tracking for at most this many
/// events or this long idle before re-reading the real cursor, so a physical
/// mouse or another app moving the pointer is picked up.
#[cfg(target_os = "macos")]
const CURSOR_RESYNC_EVENTS: u32 = 128;
#[cfg(target_os = "macos")]
const CURSOR_RESYNC_IDLE: std::time::Duration = std::time::Duration::from_millis(100);

/// The cursor position as last injected by this injector.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct TrackedCursor {
    x: f64,
    y: f64,
    events_since_sync: u32,
    updated_at: Instant,
}

/// A press that can extend into a double or triple click.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
struct LastClick {
    button: u8,
    x: f64,
    y: f64,
    at: Instant,
    count: i64,
}

/// Movement beyond this many points between presses starts a new click.
#[cfg(target_os = "macos")]
const CLICK_SLOP: f64 = 4.0;

/// Converts wire wheel pixels (browser `WheelEvent`: +dy scrolls down, +dx
/// scrolls right) to whole Quartz pixel deltas `(axis1, axis2)`. Quartz is
/// positive when the wheel moves up or left, so both axes are negated, as the
/// Windows and uinput hosts do for their own conventions. Quartz carries only
/// whole pixels, so the sub-pixel remainder is kept for the next event and a
/// slow trackpad scroll still adds up instead of rounding to nothing.
#[cfg(target_os = "macos")]
fn quartz_scroll_pixels(remainder: &mut (f32, f32), dx: f32, dy: f32) -> (i32, i32) {
    let axis = |carried: &mut f32, pixels: f32| {
        if !pixels.is_finite() {
            return 0;
        }
        let total = *carried - pixels;
        let whole = total.trunc();
        *carried = total - whole;
        whole as i32
    };
    let vertical = axis(&mut remainder.1, dy);
    let horizontal = axis(&mut remainder.0, dx);
    (vertical, horizontal)
}

/// Wire pixels per macOS `ScrollEventUnit::LINE` step for discrete mouse wheels.
/// Both standard 100px and 120px notches round to 3 lines per notch.
#[cfg(target_os = "macos")]
const DISCRETE_PIXELS_PER_LINE: f32 = 40.0;

/// Converts discrete wire scroll deltas (+dy down, +dx right) to integer Quartz
/// `ScrollEventUnit::LINE` steps `(axis1, axis2)` (positive up/left). Any
/// non-zero finite discrete notch emits at least `±1` line.
#[cfg(target_os = "macos")]
fn quartz_scroll_lines(dx: f32, dy: f32) -> (i32, i32) {
    let axis = |pixels: f32| {
        if !pixels.is_finite() || pixels == 0.0 {
            return 0;
        }
        let negated = -pixels;
        let lines = (negated / DISCRETE_PIXELS_PER_LINE)
            .round()
            .clamp(-(i16::MAX as f32), i16::MAX as f32) as i32;
        if lines == 0 {
            negated.signum() as i32
        } else {
            lines
        }
    };
    (axis(dy), axis(dx))
}

/// CoreGraphics `CGEventKeyboardSetUnicodeString` truncates past 20 UTF-16 units.
const MAX_CG_UNICODE_UTF16_UNITS: usize = 20;

/// Splits `text` into UTF-16 chunks of at most 20 code units without ever
/// splitting a surrogate pair across chunk boundaries.
fn split_utf16_chunks(text: &str) -> Vec<Vec<u16>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut buf = [0_u16; 2];
    for ch in text.chars() {
        if ch == '\0' {
            continue;
        }
        let encoded = ch.encode_utf16(&mut buf);
        if current.len() + encoded.len() > MAX_CG_UNICODE_UTF16_UNITS && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(encoded);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// macOS virtual key for a MahoRD extended key, where one exists. Print
/// Screen, Scroll Lock and Pause sit on F13-F15 on Apple keyboards, and the
/// Korean Han/Eng and Hanja keys are the Lang1/Lang2 (Kana/Eisu) keys.
#[cfg(target_os = "macos")]
fn extended_to_macos(key_code: u16) -> Option<u16> {
    use ferryx_rd_proto::extended_keys::*;
    match key_code {
        0..=0xff => Some(key_code),
        PRINT_SCREEN => Some(105),
        SCROLL_LOCK => Some(107),
        PAUSE => Some(113),
        HANGUL => Some(0x68),
        HANJA => Some(0x66),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
const NX_SUBTYPE_AUX_CONTROL_BUTTONS: std::ffi::c_short = 8;

/// IOKit `NX_KEYTYPE_*` code for a MahoRD media key, where macOS defines one.
/// `MEDIA_STOP`, `BROWSER_*`, and `F21..=F24` have no standard macOS equivalent
/// and return `None`.
fn extended_to_nx_media_key(key_code: u16) -> Option<u32> {
    use ferryx_rd_proto::extended_keys::*;
    match key_code {
        MEDIA_PLAY_PAUSE => Some(16), // NX_KEYTYPE_PLAY
        MEDIA_NEXT => Some(17),       // NX_KEYTYPE_NEXT
        MEDIA_PREVIOUS => Some(18),   // NX_KEYTYPE_PREVIOUS
        _ => None,
    }
}

/// Encodes AppKit's `NSEventTypeSystemDefined` (`NX_SUBTYPE_AUX_CONTROL_BUTTONS`)
/// `data1` payload for an auxiliary media key press (`0x0a`) or release (`0x0b`).
fn nx_media_key_data1(nx_key: u32, key_down: bool) -> isize {
    ((nx_key as isize) << 16) | ((if key_down { 0x0a } else { 0x0b }) << 8)
}

/// Posts a macOS `NSEventType::SystemDefined` auxiliary key event when `event`
/// is a `KeyDown` or `KeyUp` for a supported media key, returning `Ok(true)` if
/// handled. Calls `CGEventPost` directly because `ferryx-rd-host` enables only
/// `CGEventTypes` (not `CGEvent`) on `objc2-core-graphics`.
#[cfg(target_os = "macos")]
fn try_post_nx_media_key(event: &InputEvent) -> Result<bool, InputError> {
    use core_graphics::event::CGEventTapLocation;
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    use objc2_core_graphics::CGEvent;
    use objc2_foundation::NSPoint;
    use std::ffi::c_void;

    let is_down = match event.event_type {
        InputEventType::KeyDown => true,
        InputEventType::KeyUp => false,
        _ => return Ok(false),
    };
    let Some(nx_key) = extended_to_nx_media_key(event.key_code) else {
        return Ok(false);
    };

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventPost(tap: CGEventTapLocation, event: *const c_void);
    }

    objc2::rc::autoreleasepool(|_| {
        let flags = NSEventModifierFlags(if is_down { 0xa00 } else { 0xb00 });
        let data1 = nx_media_key_data1(nx_key, is_down);
        let ns_event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::SystemDefined,
            NSPoint::ZERO,
            flags,
            0.0,
            0,
            None,
            NX_SUBTYPE_AUX_CONTROL_BUTTONS,
            data1,
            -1,
        )
        .ok_or(InputError::EventCreation)?;
        let cg_event = ns_event.CGEvent().ok_or(InputError::EventCreation)?;
        let cg_ptr = (&*cg_event as *const CGEvent).cast::<c_void>();
        // SAFETY: `cg_event` (and `ns_event`) stay alive across the synchronous
        // `CGEventPost` call within this autorelease pool.
        unsafe {
            CGEventPost(CGEventTapLocation::HID, cg_ptr);
        }
        Ok(true)
    })
}

#[derive(Debug, Error)]
pub enum InputError {
    #[error("Accessibility access is not granted")]
    PermissionDenied,
    #[error("invalid input coordinates")]
    InvalidCoordinates,
    #[error("CoreGraphics could not create the event")]
    EventCreation,
    #[error("input rate limit exceeded")]
    RateLimited,
    #[error("input injection is available only on macOS")]
    Unsupported,
}

/// Key and unicode presses are the only events subject to the limiter.
fn is_throttled(event_type: InputEventType) -> bool {
    matches!(
        event_type,
        InputEventType::KeyDown | InputEventType::FlagsChanged | InputEventType::UnicodeChar
    )
}

struct RateLimit {
    tokens: f64,
    last_refill: Instant,
}

pub struct InputInjector {
    host_width: f32,
    host_height: f32,
    /// Top-left of the captured display in CoreGraphics global coordinates.
    /// Non-zero for every display that is not the primary one.
    origin_x: f32,
    origin_y: f32,
    rate_limit: Mutex<RateLimit>,
    // CGEventSource is !Send/!Sync: create, use, and drop on the session thread.
    #[cfg(target_os = "macos")]
    event_source: std::cell::RefCell<Option<core_graphics::event_source::CGEventSource>>,
    /// Dedicated `Private` source for Unicode events so host keyboard layouts,
    /// active IMEs (e.g. Korean), and real host modifiers cannot reinterpret key 0.
    #[cfg(target_os = "macos")]
    unicode_source: std::cell::RefCell<Option<core_graphics::event_source::CGEventSource>>,
    #[cfg(all(test, target_os = "macos"))]
    source_creations: std::cell::Cell<usize>,
    #[cfg(target_os = "macos")]
    cursor: std::cell::Cell<Option<TrackedCursor>>,
    // Track held mouse buttons, keys, and modifier sides for Reset/Drop and NX flags
    #[cfg(target_os = "macos")]
    active_mouse_buttons: std::cell::RefCell<HashSet<u8>>,
    #[cfg(target_os = "macos")]
    active_keys: std::cell::RefCell<HashSet<u16>>,
    #[cfg(target_os = "macos")]
    held_modifiers: std::cell::RefCell<ModifierKeys>,
    #[cfg(target_os = "macos")]
    pending_surrogate: std::cell::Cell<Option<u16>>,
    #[cfg(target_os = "macos")]
    last_click: std::cell::Cell<Option<LastClick>>,
    /// Sub-pixel wheel deltas `(dx, dy)` carried to the next scroll event.
    #[cfg(target_os = "macos")]
    wheel_remainder: std::cell::Cell<(f32, f32)>,
}

impl InputInjector {
    pub fn new(host_width: f32, host_height: f32) -> Self {
        Self::with_origin(host_width, host_height, 0.0, 0.0)
    }

    /// Injector for a display whose top-left sits at `(origin_x, origin_y)` in
    /// CoreGraphics global coordinates. Without the origin, input aimed at a
    /// secondary display lands on the primary one.
    pub fn with_origin(host_width: f32, host_height: f32, origin_x: f32, origin_y: f32) -> Self {
        Self {
            host_width,
            host_height,
            origin_x,
            origin_y,
            rate_limit: Mutex::new(RateLimit {
                tokens: BURST_CAPACITY,
                last_refill: Instant::now(),
            }),
            #[cfg(target_os = "macos")]
            event_source: std::cell::RefCell::new(None),
            #[cfg(target_os = "macos")]
            unicode_source: std::cell::RefCell::new(None),
            #[cfg(all(test, target_os = "macos"))]
            source_creations: std::cell::Cell::new(0),
            #[cfg(target_os = "macos")]
            cursor: std::cell::Cell::new(None),
            #[cfg(target_os = "macos")]
            active_mouse_buttons: std::cell::RefCell::new(HashSet::new()),
            #[cfg(target_os = "macos")]
            active_keys: std::cell::RefCell::new(HashSet::new()),
            #[cfg(target_os = "macos")]
            held_modifiers: std::cell::RefCell::new(ModifierKeys::default()),
            #[cfg(target_os = "macos")]
            pending_surrogate: std::cell::Cell::new(None),
            #[cfg(target_os = "macos")]
            last_click: std::cell::Cell::new(None),
            #[cfg(target_os = "macos")]
            wheel_remainder: std::cell::Cell::new((0.0, 0.0)),
        }
    }

    /// Click count for a press: apps only see a double click when the second
    /// press says so, which synthesized events never do on their own.
    #[cfg(target_os = "macos")]
    fn click_count(&self, button: u8, x: f64, y: f64, interval: f64) -> i64 {
        let now = Instant::now();
        let count = match self.last_click.get() {
            Some(last)
                if last.button == button
                    && now.duration_since(last.at).as_secs_f64() <= interval
                    && (last.x - x).abs() <= CLICK_SLOP
                    && (last.y - y).abs() <= CLICK_SLOP =>
            {
                last.count + 1
            }
            _ => 1,
        };
        self.last_click.set(Some(LastClick {
            button,
            x,
            y,
            at: now,
            count,
        }));
        count
    }

    /// Count of the press this release ends.
    #[cfg(target_os = "macos")]
    fn release_count(&self, button: u8) -> i64 {
        self.last_click
            .get()
            .filter(|last| last.button == button)
            .map_or(1, |last| last.count)
    }

    pub fn map_coordinates(&self, event: &InputEvent) -> Result<(f32, f32), InputError> {
        if !event.x.is_finite() || !event.y.is_finite() {
            return Err(InputError::InvalidCoordinates);
        }
        // Protocol convention inverts Y (1.0 - y) on wire for legacy compatibility.
        // Invert it back so (0,0) is top-left in Quartz/CoreGraphics display coordinates.
        let (x, y) = map_to_host_pixels(
            event.x.clamp(0.0, 1.0),
            (1.0 - event.y).clamp(0.0, 1.0),
            self.host_width,
            self.host_height,
        );
        // Display-local pixels are global only on the primary display.
        Ok((x + self.origin_x, y + self.origin_y))
    }

    fn allow_event(&self) -> bool {
        let mut state = self.rate_limit.lock().expect("input rate limiter poisoned");
        let now = Instant::now();
        state.tokens = (state.tokens
            + now.duration_since(state.last_refill).as_secs_f64() * MAX_EVENTS_PER_SECOND)
            .min(BURST_CAPACITY);
        state.last_refill = now;
        if state.tokens < 1.0 {
            return false;
        }
        state.tokens -= 1.0;
        true
    }

    #[cfg(target_os = "macos")]
    pub fn inject(&self, event: &InputEvent) -> Result<(), InputError> {
        if !accessibility_is_trusted() {
            return Err(InputError::PermissionDenied);
        }
        // Events that END a hold are never throttled: dropping a KeyUp, a
        // MouseUp or a Reset leaves the host with a stuck key or a stuck drag
        // that no later event can clear.
        let releases_hold = matches!(
            event.event_type,
            InputEventType::KeyUp
                | InputEventType::LeftMouseUp
                | InputEventType::RightMouseUp
                | InputEventType::MiddleMouseUp
                | InputEventType::PenUp
                | InputEventType::Reset
        );
        if is_throttled(event.event_type) && !releases_hold && !self.allow_event() {
            return Err(InputError::RateLimited);
        }
        if try_post_nx_media_key(event)? {
            return Ok(());
        }
        if event.event_type == InputEventType::Reset {
            let (x, y) = self.map_coordinates(event)?;
            let point = core_graphics::geometry::CGPoint::new(x as f64, y as f64);
            for release_event in self.create_reset_events(point)? {
                release_event.post(core_graphics::event::CGEventTapLocation::HID);
            }
            return Ok(());
        }
        if let Some(cg_event) = self.create_event(event)? {
            cg_event.post(core_graphics::event::CGEventTapLocation::HID);
            // The UnicodeChar event is a key-down on virtual key 0. Nothing
            // tracks key 0 in `active_keys`, so without posting its release the
            // HID system keeps it held and repeats it.
            if event.event_type == InputEventType::UnicodeChar {
                self.create_unicode_release(event)?
                    .post(core_graphics::event::CGEventTapLocation::HID);
            }
        }
        Ok(())
    }

    /// Injects bulk UTF-8 Unicode text using a dedicated `Private` event source,
    /// chunked into <=20 UTF-16 code units per key-down/key-up pair and
    /// rate-limited once per call rather than per character.
    #[cfg(target_os = "macos")]
    pub fn inject_unicode_text(&self, text: &str) -> Result<(), InputError> {
        if !accessibility_is_trusted() {
            return Err(InputError::PermissionDenied);
        }
        if text.is_empty() {
            return Ok(());
        }
        if !self.allow_event() {
            return Err(InputError::RateLimited);
        }
        for (down, up) in self.create_unicode_text_events(text)? {
            down.post(core_graphics::event::CGEventTapLocation::HID);
            up.post(core_graphics::event::CGEventTapLocation::HID);
        }
        Ok(())
    }

    /// Shared event source, created on first use and reused afterwards.
    #[cfg(target_os = "macos")]
    fn shared_source(&self) -> Result<core_graphics::event_source::CGEventSource, InputError> {
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let mut source = self.event_source.borrow_mut();
        if let Some(source) = source.as_ref() {
            // Clone is CFRetain, not CGEventSourceCreate. The event constructor
            // consumes this reference; the injector retains its own until drop.
            return Ok(source.clone());
        }
        #[cfg(test)]
        self.source_creations.set(self.source_creations.get() + 1);
        let created = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| InputError::EventCreation)?;
        // Do not cache failures: a later input can retry creation.
        *source = Some(created.clone());
        Ok(created)
    }

    /// Dedicated `Private` event source for Unicode text injection so host
    /// keyboard layouts / IMEs and physical modifier state stay isolated.
    #[cfg(target_os = "macos")]
    fn unicode_source(&self) -> Result<core_graphics::event_source::CGEventSource, InputError> {
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let mut source = self.unicode_source.borrow_mut();
        if let Some(source) = source.as_ref() {
            return Ok(source.clone());
        }
        let created = CGEventSource::new(CGEventSourceStateID::Private)
            .map_err(|_| InputError::EventCreation)?;
        *source = Some(created.clone());
        Ok(created)
    }

    /// Builds `(key_down, key_up)` `CGEvent` pairs for bulk UTF-8 Unicode text.
    #[cfg(target_os = "macos")]
    fn create_unicode_text_events(
        &self,
        text: &str,
    ) -> Result<Vec<(core_graphics::event::CGEvent, core_graphics::event::CGEvent)>, InputError>
    {
        use core_graphics::event::{CGEvent, CGEventFlags};

        self.pending_surrogate.set(None);
        let chunks = split_utf16_chunks(text);
        let mut pairs = Vec::with_capacity(chunks.len());
        for units in chunks {
            let down = CGEvent::new_keyboard_event(self.unicode_source()?, 0, true)
                .map_err(|_| InputError::EventCreation)?;
            down.set_string_from_utf16_unchecked(&units);
            down.set_flags(CGEventFlags::empty());

            let up = CGEvent::new_keyboard_event(self.unicode_source()?, 0, false)
                .map_err(|_| InputError::EventCreation)?;
            up.set_string("");
            up.set_flags(CGEventFlags::empty());

            pairs.push((down, up));
        }
        Ok(pairs)
    }

    /// Key-up partner for a `UnicodeChar` key-down on virtual key 0. Intentionally
    /// sets `""` to end the key-down without duplicating the character, and clears
    /// inherited modifier flags.
    #[cfg(target_os = "macos")]
    fn create_unicode_release(
        &self,
        _event: &InputEvent,
    ) -> Result<core_graphics::event::CGEvent, InputError> {
        let release =
            core_graphics::event::CGEvent::new_keyboard_event(self.unicode_source()?, 0, false)
                .map_err(|_| InputError::EventCreation)?;
        release.set_string("");
        release.set_flags(core_graphics::event::CGEventFlags::empty());
        Ok(release)
    }

    /// Synthesizes release events for every tracked mouse button, ordinary key,
    /// and modifier key, clearing all tracked state without posting.
    #[cfg(target_os = "macos")]
    fn create_reset_events(
        &self,
        point: core_graphics::geometry::CGPoint,
    ) -> Result<Vec<core_graphics::event::CGEvent>, InputError> {
        use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, CGMouseButton};

        self.pending_surrogate.set(None);
        self.wheel_remainder.set((0.0, 0.0));
        let buttons: Vec<u8> = self.active_mouse_buttons.borrow_mut().drain().collect();
        let keys: Vec<u16> = self.active_keys.borrow_mut().drain().collect();
        let modifier_actions = self.held_modifiers.borrow_mut().release_all();
        let mut events = Vec::with_capacity(buttons.len() + keys.len() + modifier_actions.len());
        for button_code in buttons {
            let (event_type, button) = match button_code {
                0 => (CGEventType::LeftMouseUp, CGMouseButton::Left),
                1 => (CGEventType::RightMouseUp, CGMouseButton::Right),
                2 => (CGEventType::OtherMouseUp, CGMouseButton::Center),
                _ => continue,
            };
            if let Ok(release_event) =
                CGEvent::new_mouse_event(self.shared_source()?, event_type, point, button)
            {
                release_event.set_flags(CGEventFlags::empty());
                events.push(release_event);
            }
        }
        for key_code in keys {
            if let Ok(release_event) =
                CGEvent::new_keyboard_event(self.shared_source()?, key_code, false)
            {
                release_event.set_flags(CGEventFlags::empty());
                events.push(release_event);
            }
        }
        for action in modifier_actions {
            if let KeyAction::Release(key_code) = action {
                if let Ok(release_event) =
                    CGEvent::new_keyboard_event(self.shared_source()?, key_code, false)
                {
                    release_event.set_flags(CGEventFlags::empty());
                    events.push(release_event);
                }
            }
        }
        Ok(events)
    }

    // Separate construction from posting so native tests never inject input.
    #[cfg(target_os = "macos")]
    fn create_event(
        &self,
        event: &InputEvent,
    ) -> Result<Option<core_graphics::event::CGEvent>, InputError> {
        use core_graphics::event::{
            CGEvent, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
        };
        use core_graphics::geometry::CGPoint;

        let (x, y) = self.map_coordinates(event)?;
        let point = CGPoint::new(x as f64, y as f64);
        let source = || self.shared_source();

        // Handle Reset by clearing all active state (posting happens in `inject`/`Drop`).
        if event.event_type == InputEventType::Reset {
            let _ = self.create_reset_events(point)?;
            return Ok(None);
        }

        let cg_event = match event.event_type {
            InputEventType::MouseMove => CGEvent::new_mouse_event(
                source()?,
                CGEventType::MouseMoved,
                point,
                CGMouseButton::Left,
            ),
            InputEventType::LeftMouseDragged => CGEvent::new_mouse_event(
                source()?,
                CGEventType::LeftMouseDragged,
                point,
                CGMouseButton::Left,
            ),
            InputEventType::RightMouseDragged => CGEvent::new_mouse_event(
                source()?,
                CGEventType::RightMouseDragged,
                point,
                CGMouseButton::Right,
            ),
            InputEventType::LeftMouseDown => {
                self.active_mouse_buttons.borrow_mut().insert(0);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::LeftMouseDown,
                    point,
                    CGMouseButton::Left,
                )
            }
            InputEventType::LeftMouseUp => {
                self.active_mouse_buttons.borrow_mut().remove(&0);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::LeftMouseUp,
                    point,
                    CGMouseButton::Left,
                )
            }
            InputEventType::RightMouseDown => {
                self.active_mouse_buttons.borrow_mut().insert(1);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::RightMouseDown,
                    point,
                    CGMouseButton::Right,
                )
            }
            InputEventType::RightMouseUp => {
                self.active_mouse_buttons.borrow_mut().remove(&1);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::RightMouseUp,
                    point,
                    CGMouseButton::Right,
                )
            }
            InputEventType::ScrollWheel => {
                if event.is_discrete_wheel() {
                    let (vertical, horizontal) =
                        quartz_scroll_lines(event.scroll_dx, event.scroll_dy);
                    if vertical == 0 && horizontal == 0 {
                        return Ok(None);
                    }
                    CGEvent::new_scroll_event(
                        source()?,
                        ScrollEventUnit::LINE,
                        2,
                        vertical,
                        horizontal,
                        0,
                    )
                } else {
                    let mut remainder = self.wheel_remainder.get();
                    let (vertical, horizontal) =
                        quartz_scroll_pixels(&mut remainder, event.scroll_dx, event.scroll_dy);
                    self.wheel_remainder.set(remainder);
                    if vertical == 0 && horizontal == 0 {
                        return Ok(None);
                    }
                    CGEvent::new_scroll_event(
                        source()?,
                        ScrollEventUnit::PIXEL,
                        2,
                        vertical,
                        horizontal,
                        0,
                    )
                }
            }
            InputEventType::KeyDown => {
                let Some(key_code) = extended_to_macos(event.key_code) else {
                    return Ok(None);
                };
                if is_modifier_key(key_code) {
                    self.held_modifiers.borrow_mut().key_changed(key_code, true);
                } else {
                    self.active_keys.borrow_mut().insert(key_code);
                }
                CGEvent::new_keyboard_event(source()?, key_code, true)
            }
            InputEventType::KeyUp => {
                let Some(key_code) = extended_to_macos(event.key_code) else {
                    return Ok(None);
                };
                if is_modifier_key(key_code) {
                    self.held_modifiers
                        .borrow_mut()
                        .key_changed(key_code, false);
                } else {
                    self.active_keys.borrow_mut().remove(&key_code);
                }
                CGEvent::new_keyboard_event(source()?, key_code, false)
            }
            InputEventType::FlagsChanged => {
                if event.key_code >= 0x100 {
                    return Ok(None);
                }
                self.held_modifiers
                    .borrow_mut()
                    .flags_changed(event.key_code, event.modifiers);
                CGEvent::new_keyboard_event(source()?, event.key_code, true)
            }
            InputEventType::MiddleMouseDown => {
                self.active_mouse_buttons.borrow_mut().insert(2);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::OtherMouseDown,
                    point,
                    CGMouseButton::Center,
                )
            }
            InputEventType::MiddleMouseUp => {
                self.active_mouse_buttons.borrow_mut().remove(&2);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::OtherMouseUp,
                    point,
                    CGMouseButton::Center,
                )
            }
            InputEventType::PenMove => CGEvent::new_mouse_event(
                source()?,
                CGEventType::MouseMoved,
                point,
                CGMouseButton::Left,
            ),
            InputEventType::PenDown => {
                self.active_mouse_buttons.borrow_mut().insert(0);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::LeftMouseDown,
                    point,
                    CGMouseButton::Left,
                )
            }
            InputEventType::PenUp => {
                self.active_mouse_buttons.borrow_mut().remove(&0);
                CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::LeftMouseUp,
                    point,
                    CGMouseButton::Left,
                )
            }
            InputEventType::UnicodeChar => {
                let code = event.key_code;
                let unicode_str = if (0xD800..=0xDBFF).contains(&code) {
                    self.pending_surrogate.set(Some(code));
                    return Ok(None);
                } else if (0xDC00..=0xDFFF).contains(&code) {
                    if let Some(high) = self.pending_surrogate.take() {
                        String::from_utf16_lossy(&[high, code])
                    } else {
                        String::from_utf16_lossy(&[code])
                    }
                } else {
                    self.pending_surrogate.set(None);
                    String::from_utf16_lossy(&[code])
                };
                let cg_event = CGEvent::new_keyboard_event(self.unicode_source()?, 0, true)
                    .map_err(|_| InputError::EventCreation)?;
                cg_event.set_string(&unicode_str);
                cg_event.set_flags(core_graphics::event::CGEventFlags::empty());
                return Ok(Some(cg_event));
            }
            InputEventType::RelativeMove => {
                if !event.scroll_dx.is_finite() || !event.scroll_dy.is_finite() {
                    return Err(InputError::InvalidCoordinates);
                }
                let dx = f64::from(event.scroll_dx.round());
                let dy = f64::from(event.scroll_dy.round());
                // Pointer-locked clients send deltas only. Start from where the
                // cursor actually is and carry the delta fields so applications
                // reading raw motion see the movement, not just the new point.
                let current = self.cursor_for_relative(|| {
                    CGEvent::new(source()?)
                        .map(|event| {
                            let location = event.location();
                            (location.x, location.y)
                        })
                        .map_err(|_| InputError::EventCreation)
                })?;
                let target = CGPoint::new(current.0 + dx, current.1 + dy);
                let moved = CGEvent::new_mouse_event(
                    source()?,
                    CGEventType::MouseMoved,
                    target,
                    CGMouseButton::Left,
                )
                .map_err(|_| InputError::EventCreation)?;
                self.track_cursor(target.x, target.y, false);
                moved.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx as i64);
                moved.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy as i64);
                let flags =
                    cg_flags_with_held(event.modifiers, self.held_modifiers.borrow().held_keys());
                moved.set_flags(flags);
                return Ok(Some(moved));
            }
            InputEventType::Reset
            | InputEventType::GamepadAxis
            | InputEventType::GamepadButtonDown
            | InputEventType::GamepadButtonUp => return Ok(None),
        }
        .map_err(|_| InputError::EventCreation)?;
        // Absolute pointer events tell us exactly where the cursor now is.
        if matches!(
            event.event_type,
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
                | InputEventType::PenUp
        ) {
            self.track_cursor(point.x, point.y, true);
        }
        let click = match event.event_type {
            InputEventType::LeftMouseDown | InputEventType::PenDown => Some((0, true)),
            InputEventType::RightMouseDown => Some((1, true)),
            InputEventType::MiddleMouseDown => Some((2, true)),
            InputEventType::LeftMouseUp | InputEventType::PenUp => Some((0, false)),
            InputEventType::RightMouseUp => Some((1, false)),
            InputEventType::MiddleMouseUp => Some((2, false)),
            _ => None,
        };
        if let Some((button, down)) = click {
            let count = if down {
                self.click_count(button, point.x, point.y, double_click_interval())
            } else {
                self.release_count(button)
            };
            cg_event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, count);
        }
        let flags = cg_flags_with_held(event.modifiers, self.held_modifiers.borrow().held_keys());
        cg_event.set_flags(flags);
        Ok(Some(cg_event))
    }

    /// Where a relative move starts. Uses the tracked position and only calls
    /// `read` (a CGEvent create-for-read) when nothing is tracked or the track is
    /// stale, which is the common case only for the first move after idle.
    #[cfg(target_os = "macos")]
    fn cursor_for_relative(
        &self,
        read: impl FnOnce() -> Result<(f64, f64), InputError>,
    ) -> Result<(f64, f64), InputError> {
        if let Some(tracked) = self.cursor.get() {
            if tracked.events_since_sync < CURSOR_RESYNC_EVENTS
                && tracked.updated_at.elapsed() < CURSOR_RESYNC_IDLE
            {
                return Ok((tracked.x, tracked.y));
            }
        }
        let (x, y) = read()?;
        self.track_cursor(x, y, true);
        Ok((x, y))
    }

    /// Records the injected position. `authoritative` positions (absolute
    /// events, or a fresh read) restart the resync counter.
    #[cfg(target_os = "macos")]
    fn track_cursor(&self, x: f64, y: f64, authoritative: bool) {
        let events_since_sync = if authoritative {
            0
        } else {
            self.cursor
                .get()
                .map_or(0, |tracked| tracked.events_since_sync + 1)
        };
        self.cursor.set(Some(TrackedCursor {
            x,
            y,
            events_since_sync,
            updated_at: Instant::now(),
        }));
    }

    #[cfg(not(target_os = "macos"))]
    pub fn inject(&self, _event: &InputEvent) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn inject_unicode_text(&self, _text: &str) -> Result<(), InputError> {
        Err(InputError::Unsupported)
    }
}

/// The host user's double-click interval in seconds.
#[cfg(target_os = "macos")]
fn double_click_interval() -> f64 {
    objc2_app_kit::NSEvent::doubleClickInterval()
}

#[cfg(target_os = "macos")]
const NX_DEVICELCTLKEYMASK: u64 = 0x0001;
#[cfg(target_os = "macos")]
const NX_DEVICELSHIFTKEYMASK: u64 = 0x0002;
#[cfg(target_os = "macos")]
const NX_DEVICERSHIFTKEYMASK: u64 = 0x0004;
#[cfg(target_os = "macos")]
const NX_DEVICELCMDKEYMASK: u64 = 0x0008;
#[cfg(target_os = "macos")]
const NX_DEVICERCMDKEYMASK: u64 = 0x0010;
#[cfg(target_os = "macos")]
const NX_DEVICELALTKEYMASK: u64 = 0x0020;
#[cfg(target_os = "macos")]
const NX_DEVICERALTKEYMASK: u64 = 0x0040;
#[cfg(target_os = "macos")]
const NX_DEVICERCTLKEYMASK: u64 = 0x2000;

#[cfg(target_os = "macos")]
fn cg_flags_with_held(modifiers: Modifiers, held: &[u16]) -> core_graphics::event::CGEventFlags {
    use core_graphics::event::CGEventFlags;
    let mut raw: u64 = 0;
    if modifiers.contains(Modifiers::SHIFT) {
        raw |= CGEventFlags::CGEventFlagShift.bits();
        let left = held.contains(&56);
        let right = held.contains(&60);
        if left || !right {
            raw |= NX_DEVICELSHIFTKEYMASK;
        }
        if right {
            raw |= NX_DEVICERSHIFTKEYMASK;
        }
    }
    if modifiers.contains(Modifiers::CONTROL) {
        raw |= CGEventFlags::CGEventFlagControl.bits();
        let left = held.contains(&59);
        let right = held.contains(&62);
        if left || !right {
            raw |= NX_DEVICELCTLKEYMASK;
        }
        if right {
            raw |= NX_DEVICERCTLKEYMASK;
        }
    }
    if modifiers.contains(Modifiers::OPTION) {
        raw |= CGEventFlags::CGEventFlagAlternate.bits();
        let left = held.contains(&58);
        let right = held.contains(&61);
        if left || !right {
            raw |= NX_DEVICELALTKEYMASK;
        }
        if right {
            raw |= NX_DEVICERALTKEYMASK;
        }
    }
    if modifiers.contains(Modifiers::COMMAND) {
        raw |= CGEventFlags::CGEventFlagCommand.bits();
        let left = held.contains(&55);
        let right = held.contains(&54);
        if left || !right {
            raw |= NX_DEVICELCMDKEYMASK;
        }
        if right {
            raw |= NX_DEVICERCMDKEYMASK;
        }
    }
    if modifiers.contains(Modifiers::CAPS_LOCK) {
        raw |= CGEventFlags::CGEventFlagAlphaShift.bits();
    }
    CGEventFlags::from_bits_retain(raw)
}

#[cfg(target_os = "macos")]
pub fn accessibility_is_trusted() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
    }
    unsafe { AXIsProcessTrusted() != 0 }
}

#[cfg(not(target_os = "macos"))]
pub fn accessibility_is_trusted() -> bool {
    false
}

#[cfg(target_os = "macos")]
pub fn request_accessibility() -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::string::CFString;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        static kAXTrustedCheckOptionPrompt: core_foundation::string::CFStringRef;
        fn AXIsProcessTrustedWithOptions(
            options: core_foundation::dictionary::CFDictionaryRef,
        ) -> u8;
    }

    unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
        AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) != 0
    }
}

#[cfg(not(target_os = "macos"))]
pub fn request_accessibility() -> bool {
    false
}

/// Releases anything the remote user was still holding when the session ends.
/// Without this, dropping the injector after a KeyDown or a MouseDown leaves the
/// host repeating a key or stuck mid-drag: a dropped connection can never
/// deliver the matching up event or an explicit Reset.
#[cfg(target_os = "macos")]
impl Drop for InputInjector {
    fn drop(&mut self) {
        self.pending_surrogate.set(None);
        if self.active_mouse_buttons.borrow().is_empty()
            && self.active_keys.borrow().is_empty()
            && !self.held_modifiers.borrow().has_held()
        {
            return;
        }
        // Synthesizing events without Accessibility access cannot reach the
        // host, so skip the work entirely, exactly as `inject` does.
        if !accessibility_is_trusted() {
            return;
        }
        // Release every tracked button, key, and modifier. Errors are unactionable during drop.
        if let Ok(events) =
            self.create_reset_events(core_graphics::geometry::CGPoint::new(0.0, 0.0))
        {
            for release_event in events {
                release_event.post(core_graphics::event::CGEventTapLocation::HID);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn source_is_created_once_for_equal_mixed_input_workload() {
        use core_graphics::event::{CGEventFlags, CGEventType, EventField};

        // Given every wire event and every supported modifier combination.
        let cases = [
            (
                InputEventType::MouseMove,
                0,
                Some(CGEventType::MouseMoved),
                Some(0),
            ),
            (
                InputEventType::LeftMouseDown,
                0,
                Some(CGEventType::LeftMouseDown),
                Some(0),
            ),
            (
                InputEventType::LeftMouseUp,
                0,
                Some(CGEventType::LeftMouseUp),
                Some(0),
            ),
            (
                InputEventType::RightMouseDown,
                0,
                Some(CGEventType::RightMouseDown),
                Some(1),
            ),
            (
                InputEventType::RightMouseUp,
                0,
                Some(CGEventType::RightMouseUp),
                Some(1),
            ),
            (
                InputEventType::ScrollWheel,
                0,
                Some(CGEventType::ScrollWheel),
                None,
            ),
            (InputEventType::KeyDown, 6, Some(CGEventType::KeyDown), None),
            (InputEventType::KeyUp, 6, Some(CGEventType::KeyUp), None),
            (
                InputEventType::FlagsChanged,
                56,
                Some(CGEventType::FlagsChanged),
                None,
            ),
            (
                InputEventType::LeftMouseDragged,
                0,
                Some(CGEventType::LeftMouseDragged),
                Some(0),
            ),
            (
                InputEventType::RightMouseDragged,
                0,
                Some(CGEventType::RightMouseDragged),
                Some(1),
            ),
            (
                InputEventType::MiddleMouseDown,
                0,
                Some(CGEventType::OtherMouseDown),
                Some(2),
            ),
            (
                InputEventType::MiddleMouseUp,
                0,
                Some(CGEventType::OtherMouseUp),
                Some(2),
            ),
            (InputEventType::Reset, 0, None, None),
            (
                InputEventType::RelativeMove,
                0,
                Some(CGEventType::MouseMoved),
                None,
            ),
        ];
        let injector = InputInjector::new(1920.0, 1080.0);
        let mut events = 0;
        let started = Instant::now();

        // When constructing (never posting) the identical workload on one thread.
        for _ in 0..16 {
            for mask in (0..32).rev() {
                let expected_flags = [
                    CGEventFlags::CGEventFlagShift.bits() | NX_DEVICELSHIFTKEYMASK,
                    CGEventFlags::CGEventFlagControl.bits() | NX_DEVICELCTLKEYMASK,
                    CGEventFlags::CGEventFlagAlternate.bits() | NX_DEVICELALTKEYMASK,
                    CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK,
                    CGEventFlags::CGEventFlagAlphaShift.bits(),
                ]
                .into_iter()
                .enumerate()
                .fold(0_u64, |bits, (bit, flag)| {
                    if mask & (1 << bit) != 0 {
                        bits | flag
                    } else {
                        bits
                    }
                });
                let expected_flags = CGEventFlags::from_bits_retain(expected_flags);
                for (event_type, key_code, expected_type, button) in cases {
                    let input = InputEvent {
                        event_type,
                        key_code,
                        x: 0.25,
                        y: 0.75,
                        // Unknown wire bits must not leak into Quartz flags either.
                        modifiers: Modifiers::from_bits_retain(mask | 0x8000),
                        scroll_dx: -2.6,
                        scroll_dy: 3.6,
                    };
                    let output = injector.create_event(&input).unwrap();
                    // Then the source state, flags, types, and payload stay identical.
                    match (output, expected_type) {
                        (None, None) => {}
                        (Some(output), Some(expected_type)) => {
                            events += 1;
                            assert_eq!(output.get_type() as u32, expected_type as u32);
                            assert_eq!(output.get_flags(), expected_flags);
                            assert_eq!(
                                output.get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID),
                                1
                            );
                            if let Some(button) = button {
                                let location = output.location();
                                assert_eq!((location.x, location.y), (480.0, 270.0));
                                assert_eq!(
                                    output.get_integer_value_field(
                                        EventField::MOUSE_EVENT_BUTTON_NUMBER
                                    ),
                                    button
                                );
                            }
                            match event_type {
                                InputEventType::KeyDown
                                | InputEventType::KeyUp
                                | InputEventType::FlagsChanged => {
                                    assert_eq!(
                                        output.get_integer_value_field(
                                            EventField::KEYBOARD_EVENT_KEYCODE
                                        ),
                                        i64::from(key_code)
                                    );
                                }
                                InputEventType::ScrollWheel => {
                                    // +3.6 px down is 3-4 px wheel-down (negative
                                    // in Quartz) and -2.6 px left is 2-3 px
                                    // wheel-left (positive), as the remainder
                                    // carries between events.
                                    let vertical = output.get_integer_value_field(
                                        EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1,
                                    );
                                    let horizontal = output.get_integer_value_field(
                                        EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
                                    );
                                    assert!((-4..=-3).contains(&vertical), "{vertical}");
                                    assert!((2..=3).contains(&horizontal), "{horizontal}");
                                }
                                InputEventType::MouseMove
                                | InputEventType::LeftMouseDown
                                | InputEventType::LeftMouseUp
                                | InputEventType::RightMouseDown
                                | InputEventType::RightMouseUp
                                | InputEventType::LeftMouseDragged
                                | InputEventType::RightMouseDragged
                                | InputEventType::MiddleMouseDown
                                | InputEventType::MiddleMouseUp
                                | InputEventType::Reset
                                | InputEventType::RelativeMove
                                | InputEventType::GamepadAxis
                                | InputEventType::GamepadButtonDown
                                | InputEventType::GamepadButtonUp
                                | InputEventType::PenMove
                                | InputEventType::PenDown
                                | InputEventType::PenUp
                                | InputEventType::UnicodeChar => {}
                            }
                        }
                        _ => panic!("unexpected event/no-op for {event_type:?}"),
                    }
                }
            }
        }
        println!(
            "inputs=7680 events={events} source_creations={} elapsed_us={}",
            injector.source_creations.get(),
            started.elapsed().as_micros()
        );
        assert_eq!(events, 7168);
        assert_eq!(injector.source_creations.get(), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn wheel_pixels_flip_to_quartz_and_carry_subpixel_remainders() {
        let mut remainder = (0.0, 0.0);
        // A browser notch down (+dy) is wheel-down, negative in Quartz; +dx
        // (scroll right) is negative on Quartz's second axis.
        assert_eq!(quartz_scroll_pixels(&mut remainder, 0.0, 100.0), (-100, 0));
        assert_eq!(
            quartz_scroll_pixels(&mut remainder, 40.0, -100.0),
            (100, -40)
        );
        // Slow trackpad deltas below one pixel accumulate instead of vanishing.
        let moved: i32 = (0..12)
            .map(|_| quartz_scroll_pixels(&mut remainder, 0.0, 0.25).0)
            .sum();
        assert_eq!(moved, -3);
        // Non-finite deltas move nothing and keep the carried remainder usable.
        assert_eq!(
            quartz_scroll_pixels(&mut remainder, f32::NAN, f32::INFINITY),
            (0, 0)
        );
        assert_eq!(quartz_scroll_pixels(&mut remainder, 0.0, 1.0), (-1, 0));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sub_pixel_scroll_posts_nothing_until_a_whole_pixel_accumulates() {
        use core_graphics::event::EventField;

        let injector = InputInjector::new(1920.0, 1080.0);
        let scroll = InputEvent {
            event_type: InputEventType::ScrollWheel,
            x: 0.5,
            y: 0.5,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.6,
        };
        assert!(injector.create_event(&scroll).unwrap().is_none());
        let event = injector.create_event(&scroll).unwrap().unwrap();
        assert_eq!(
            event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
            -1
        );
        // Reset drops the carried fraction so a new gesture starts clean.
        injector
            .create_event(&InputEvent {
                event_type: InputEventType::Reset,
                ..scroll
            })
            .unwrap();
        assert!(injector.create_event(&scroll).unwrap().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn relative_move_carries_deltas_and_unicode_char_is_released() {
        use core_graphics::event::{CGEventType, EventField};

        // Given a pointer-locked delta and a typed character.
        let injector = InputInjector::new(1920.0, 1080.0);
        let relative = InputEvent {
            event_type: InputEventType::RelativeMove,
            x: 0.0,
            y: 0.0,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: -7.4,
            scroll_dy: 3.6,
        };
        // When constructing the injected events.
        let moved = injector.create_event(&relative).unwrap().unwrap();
        let unicode = InputEvent {
            event_type: InputEventType::UnicodeChar,
            key_code: u16::from(b'q'),
            ..relative
        };
        let down = injector.create_event(&unicode).unwrap().unwrap();
        let up = injector.create_unicode_release(&unicode).unwrap();

        // Then relative motion reports the rounded deltas rather than a no-op.
        assert_eq!(moved.get_type() as u32, CGEventType::MouseMoved as u32);
        assert_eq!(
            moved.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X),
            -7
        );
        assert_eq!(
            moved.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y),
            4
        );
        // And the Unicode key-down has a matching key-up on the same virtual key.
        assert_eq!(down.get_type() as u32, CGEventType::KeyDown as u32);
        assert_eq!(up.get_type() as u32, CGEventType::KeyUp as u32);
        assert_eq!(
            up.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
            down.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE)
        );
        // Non-finite deltas are rejected instead of injecting garbage motion.
        assert!(matches!(
            injector.create_event(&InputEvent {
                scroll_dy: f32::INFINITY,
                ..relative
            }),
            Err(InputError::InvalidCoordinates)
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn noops_and_invalid_coordinates_do_not_create_sources() {
        // Given a fresh injector with no native resources yet.
        let injector = InputInjector::new(100.0, 50.0);
        // When Reset, non-finite deltas, and invalid input arrive before real events.
        for event_type in [InputEventType::Reset, InputEventType::RelativeMove] {
            let event = InputEvent {
                event_type,
                x: 0.0,
                y: 0.0,
                key_code: 0,
                modifiers: Modifiers::COMMAND,
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            };
            if event_type == InputEventType::Reset {
                assert!(injector.create_event(&event).unwrap().is_none());
            } else {
                assert!(matches!(
                    injector.create_event(&InputEvent {
                        scroll_dx: f32::NAN,
                        ..event
                    }),
                    Err(InputError::InvalidCoordinates)
                ));
            }
            assert!(matches!(
                injector.create_event(&InputEvent {
                    x: f32::NAN,
                    ..event
                }),
                Err(InputError::InvalidCoordinates)
            ));
        }
        // Then they neither allocate a source nor manufacture an OS event.
        assert_eq!(injector.source_creations.get(), 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn event_flags_are_isolated_across_reset_and_injector_lifetimes() {
        use core_graphics::event::{CGEventFlags, EventField};

        // Given a modifier-bearing event that remains alive across Reset and drop.
        let first = InputInjector::new(100.0, 50.0);
        let second = InputInjector::new(100.0, 50.0);
        let input = InputEvent {
            event_type: InputEventType::KeyDown,
            x: 0.0,
            y: 0.0,
            key_code: 6,
            modifiers: Modifiers::COMMAND,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let held = first.create_event(&input).unwrap().unwrap();
        // When a different injector and the reset injector construct unmodified keys.
        assert!(first
            .create_event(&InputEvent {
                event_type: InputEventType::Reset,
                ..input
            })
            .unwrap()
            .is_none());
        let clear_input = InputEvent {
            modifiers: Modifiers::empty(),
            ..input
        };
        let clear_first = first.create_event(&clear_input).unwrap().unwrap();
        let clear_second = second.create_event(&clear_input).unwrap().unwrap();
        let creations = (first.source_creations.get(), second.source_creations.get());
        drop(first);
        drop(second);
        // Then retained events stay valid, with no inherited/sticky modifiers.
        assert_eq!(
            held.get_flags(),
            CGEventFlags::from_bits_retain(
                CGEventFlags::CGEventFlagCommand.bits() | NX_DEVICELCMDKEYMASK
            )
        );
        for event in [clear_first, clear_second] {
            assert_eq!(event.get_flags(), CGEventFlags::empty());
            assert_eq!(
                event.get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID),
                1
            );
            assert_eq!(
                event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
                6
            );
        }
        assert_eq!(creations, (1, 1));
    }

    #[test]
    fn pointer_motion_is_never_throttled_but_key_presses_are() {
        for motion in [
            InputEventType::MouseMove,
            InputEventType::RelativeMove,
            InputEventType::LeftMouseDragged,
            InputEventType::RightMouseDragged,
            InputEventType::PenMove,
            InputEventType::ScrollWheel,
        ] {
            assert!(!is_throttled(motion), "{motion:?} must not be dropped");
        }
        assert!(is_throttled(InputEventType::KeyDown));
        assert!(is_throttled(InputEventType::UnicodeChar));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn relative_moves_track_position_without_rereading_the_cursor() {
        use std::cell::Cell;
        let injector = InputInjector::new(100.0, 100.0);
        let reads = Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Ok((10.0, 20.0))
        };
        // First move has nothing tracked: one read.
        assert_eq!(injector.cursor_for_relative(read).unwrap(), (10.0, 20.0));
        injector.track_cursor(13.0, 18.0, false);
        // Following moves use the tracked position with no further reads.
        for _ in 0..(CURSOR_RESYNC_EVENTS - 2) {
            let tracked = injector.cursor_for_relative(read).unwrap();
            assert_eq!(tracked, (13.0, 18.0));
            injector.track_cursor(tracked.0, tracked.1, false);
        }
        assert_eq!(reads.get(), 1);
        // After the resync budget the real cursor is consulted again.
        injector.track_cursor(0.0, 0.0, false);
        injector.track_cursor(0.0, 0.0, false);
        assert_eq!(injector.cursor_for_relative(read).unwrap(), (10.0, 20.0));
        assert_eq!(reads.get(), 2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn absolute_events_reset_the_tracked_cursor() {
        let injector = InputInjector::new(200.0, 100.0);
        let event = InputEvent {
            event_type: InputEventType::MouseMove,
            x: 0.5,
            y: 0.5,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        injector.create_event(&event).unwrap();
        let tracked = injector
            .cursor_for_relative(|| panic!("tracked position must be used"))
            .unwrap();
        assert_eq!(tracked, (100.0, 50.0));
    }

    #[test]
    fn normalized_coordinates_map_to_absolute_host_pixels() {
        let injector = InputInjector::new(1920.0, 1080.0);
        let event = InputEvent {
            event_type: InputEventType::MouseMove,
            x: 0.25,
            y: 0.75,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        assert_eq!(injector.map_coordinates(&event).unwrap(), (480.0, 270.0));
    }

    #[test]
    fn secondary_display_origin_offsets_mapped_pixels() {
        // Given a display whose top-left is left of and above the primary one.
        let injector = InputInjector::with_origin(1920.0, 1080.0, -1920.0, -240.0);
        let event = InputEvent {
            event_type: InputEventType::MouseMove,
            x: 0.25,
            y: 0.75,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        // When mapping wire coordinates, they land in that display, not the primary.
        assert_eq!(injector.map_coordinates(&event).unwrap(), (-1440.0, 30.0));
    }

    #[test]
    fn coordinates_are_clamped_and_nan_is_rejected() {
        let injector = InputInjector::new(100.0, 50.0);
        let mut event = InputEvent {
            event_type: InputEventType::MouseMove,
            x: -1.0,
            y: 2.0,
            key_code: 0,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        assert_eq!(injector.map_coordinates(&event).unwrap(), (0.0, 0.0));
        event.x = f32::NAN;
        assert!(matches!(
            injector.map_coordinates(&event),
            Err(InputError::InvalidCoordinates)
        ));
    }

    #[test]
    fn unicode_surrogate_pairs_are_combined_into_single_event() {
        let injector = InputInjector::new(1920.0, 1080.0);
        // Emoji '😀' (U+1F600) encoded in UTF-16: 0xD83D (high), 0xDE00 (low)
        let high = InputEvent {
            event_type: InputEventType::UnicodeChar,
            x: 0.0,
            y: 0.0,
            key_code: 0xD83D,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let low = InputEvent {
            event_type: InputEventType::UnicodeChar,
            x: 0.0,
            y: 0.0,
            key_code: 0xDE00,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };

        // High surrogate alone returns None (waits for low surrogate)
        let res_high = injector.create_event(&high).unwrap();
        assert!(res_high.is_none());

        // Low surrogate completes the pair and produces the combined emoji event
        let res_low = injector.create_event(&low).unwrap();
        assert!(res_low.is_some());

        // Regular BMP char ('A' = 0x0041) produces event immediately
        let bmp = InputEvent {
            event_type: InputEventType::UnicodeChar,
            x: 0.0,
            y: 0.0,
            key_code: 0x0041,
            modifiers: Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let res_bmp = injector.create_event(&bmp).unwrap();
        assert!(res_bmp.is_some());
    }

    #[test]
    fn extended_to_nx_media_key_maps_supported_media_keys_only() {
        use ferryx_rd_proto::extended_keys::*;
        assert_eq!(extended_to_nx_media_key(MEDIA_PLAY_PAUSE), Some(16));
        assert_eq!(extended_to_nx_media_key(MEDIA_NEXT), Some(17));
        assert_eq!(extended_to_nx_media_key(MEDIA_PREVIOUS), Some(18));
        for unsupported in [
            MEDIA_STOP,
            BROWSER_BACK,
            BROWSER_FORWARD,
            BROWSER_REFRESH,
            BROWSER_STOP,
            BROWSER_SEARCH,
            BROWSER_FAVORITES,
            BROWSER_HOME,
            F21,
            F22,
            F23,
            F24,
            PRINT_SCREEN,
            0,
        ] {
            assert_eq!(
                extended_to_nx_media_key(unsupported),
                None,
                "unexpected NX media key for {unsupported:#06x}"
            );
        }
    }

    #[test]
    fn nx_media_key_data1_encodes_key_and_transition_bits() {
        assert_eq!(nx_media_key_data1(16, true), 0x0010_0a00);
        assert_eq!(nx_media_key_data1(16, false), 0x0010_0b00);
        assert_eq!(nx_media_key_data1(17, true), 0x0011_0a00);
        assert_eq!(nx_media_key_data1(17, false), 0x0011_0b00);
        assert_eq!(nx_media_key_data1(18, true), 0x0012_0a00);
        assert_eq!(nx_media_key_data1(18, false), 0x0012_0b00);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unicode_events_clear_modifier_flags() {
        use core_graphics::event::CGEventFlags;

        let injector = InputInjector::new(1920.0, 1080.0);
        let unicode = InputEvent {
            event_type: InputEventType::UnicodeChar,
            x: 0.0,
            y: 0.0,
            key_code: u16::from(b'a'),
            // All five wire modifiers (Shift, Control, Option, Command, CapsLock).
            modifiers: Modifiers::from_bits_retain(0x1f),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let down = injector.create_event(&unicode).unwrap().unwrap();
        let up = injector.create_unicode_release(&unicode).unwrap();
        assert_eq!(down.get_flags(), CGEventFlags::empty());
        assert_eq!(up.get_flags(), CGEventFlags::empty());
        // Unicode events use a dedicated Private source (unique ID != HIDSystemState 1 / CombinedSessionState 0).
        let down_source =
            down.get_integer_value_field(core_graphics::event::EventField::EVENT_SOURCE_STATE_ID);
        let up_source =
            up.get_integer_value_field(core_graphics::event::EventField::EVENT_SOURCE_STATE_ID);
        assert_ne!(down_source, 1);
        assert_ne!(down_source, 0);
        assert_eq!(down_source, up_source);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn discrete_wheel_uses_line_unit_and_pixel_wheel_uses_pixel_unit() {
        use core_graphics::event::EventField;

        let injector = InputInjector::new(1920.0, 1080.0);
        let discrete = InputEvent::scroll_wheel(0.5, 0.5, 0.0, 120.0, Modifiers::empty(), true);
        let line_event = injector.create_event(&discrete).unwrap().unwrap();
        assert_eq!(
            line_event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
            0
        );
        assert_eq!(
            line_event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
            -3
        );

        // Even a small non-zero discrete notch emits at least ±1 line.
        let small_discrete =
            InputEvent::scroll_wheel(0.5, 0.5, -5.0, 5.0, Modifiers::empty(), true);
        let small_line = injector.create_event(&small_discrete).unwrap().unwrap();
        assert_eq!(
            small_line.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
            0
        );
        assert_eq!(
            small_line.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1),
            -1
        );
        assert_eq!(
            small_line.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2),
            1
        );

        let pixel = InputEvent::scroll_wheel(0.5, 0.5, 0.0, 12.0, Modifiers::empty(), false);
        let pixel_event = injector.create_event(&pixel).unwrap().unwrap();
        assert_eq!(
            pixel_event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS),
            1
        );
        assert_eq!(
            pixel_event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1),
            -12
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn modifier_sides_set_nx_device_flags_and_reset_releases_held_modifiers() {
        use core_graphics::event::{CGEventFlags, EventField};

        let injector = InputInjector::new(1920.0, 1080.0);
        let right_shift_down = InputEvent {
            event_type: InputEventType::FlagsChanged,
            x: 0.0,
            y: 0.0,
            key_code: 60,
            modifiers: Modifiers::SHIFT,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let rs_event = injector.create_event(&right_shift_down).unwrap().unwrap();
        assert_eq!(
            rs_event.get_flags().bits(),
            CGEventFlags::CGEventFlagShift.bits() | NX_DEVICERSHIFTKEYMASK
        );

        let right_cmd_down = InputEvent {
            event_type: InputEventType::FlagsChanged,
            x: 0.0,
            y: 0.0,
            key_code: 54,
            modifiers: Modifiers::SHIFT | Modifiers::COMMAND,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let rc_event = injector.create_event(&right_cmd_down).unwrap().unwrap();
        assert_eq!(
            rc_event.get_flags().bits(),
            CGEventFlags::CGEventFlagShift.bits()
                | NX_DEVICERSHIFTKEYMASK
                | CGEventFlags::CGEventFlagCommand.bits()
                | NX_DEVICERCMDKEYMASK
        );

        assert!(injector.held_modifiers.borrow().has_held());
        let releases = injector
            .create_reset_events(core_graphics::geometry::CGPoint::new(0.0, 0.0))
            .unwrap();
        assert!(!injector.held_modifiers.borrow().has_held());
        assert_eq!(releases.len(), 2);
        let mut released_codes: Vec<i64> = releases
            .iter()
            .map(|e| {
                assert_eq!(e.get_flags(), CGEventFlags::empty());
                e.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE)
            })
            .collect();
        released_codes.sort();
        assert_eq!(released_codes, vec![54, 60]);
    }

    #[test]
    fn unicode_text_chunking_respects_20_unit_cap_and_surrogate_boundaries() {
        // 19 ASCII chars + 1 emoji (2 UTF-16 units) = 21 units -> must split 19 + 2, never 20 + 1.
        let text = format!("{}🚀안녕", "a".repeat(19));
        let chunks = split_utf16_chunks(&text);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), 19);
        assert_eq!(chunks[1].len(), 4); // 2 surrogate units + 2 Hangul BMP units
        let reconstructed: String = chunks
            .iter()
            .map(|units| String::from_utf16(units).expect("valid UTF-16 chunk"))
            .collect();
        assert_eq!(reconstructed, text);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unicode_text_events_use_private_source_and_clear_flags() {
        use core_graphics::event::{CGEventFlags, CGEventType, EventField};

        let injector = InputInjector::new(1920.0, 1080.0);
        let text = format!("{}🚀한글", "x".repeat(19));
        let pairs = injector.create_unicode_text_events(&text).unwrap();
        assert_eq!(pairs.len(), 2);
        let expected_source = pairs[0]
            .0
            .get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID);
        assert_ne!(expected_source, 1);
        assert_ne!(expected_source, 0);
        for (down, up) in &pairs {
            assert_eq!(down.get_type() as u32, CGEventType::KeyDown as u32);
            assert_eq!(up.get_type() as u32, CGEventType::KeyUp as u32);
            assert_eq!(down.get_flags(), CGEventFlags::empty());
            assert_eq!(up.get_flags(), CGEventFlags::empty());
            assert_eq!(
                down.get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID),
                expected_source
            );
            assert_eq!(
                up.get_integer_value_field(EventField::EVENT_SOURCE_STATE_ID),
                expected_source
            );
        }
    }
}
