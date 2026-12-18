//! Off-screen (windowless) Chromium tabs, used where Ferryx's window cannot hold the engine's
//! own windows (a native Wayland session on Linux) and by a headless engine with no Ferryx
//! window at all (any OS).
//!
//! The engine paints each tab into a shared-memory file it creates in a directory private to
//! the user (Linux: the runtime directory; macOS and Windows: the user's temporary directory)
//! and announces with [`crate::Event::OsrBuffer`]. Ferryx opens that file and unlinks it. On
//! Wayland it shows the slots on a `wl_subsurface` over the pane straight from the shared pages
//! (`wl_shm`); a headless engine's frames are read out of the file. No pixel crosses the pipe.
//! Each painted frame is one
//! [`crate::Event::OsrFrame`] line naming the slot and its damage rectangles; Ferryx hands a
//! slot back with [`crate::Command::OsrRelease`] once it is done with it.
//!
//! Pixels are 32-bit BGRA in memory (CEF's `OnPaint` format), which is `WL_SHM_FORMAT_XRGB8888`
//! on a little-endian machine.

use crate::Rect;

/// Slots in one shared buffer: the one on screen, one the compositor may still read, and one
/// the engine paints into.
pub const SLOT_COUNT: u32 = 3;
/// Bytes per pixel of a frame (BGRA).
pub const BYTES_PER_PIXEL: u32 = 4;
/// The largest frame side the engine paints, in pixels (Chromium's own texture limit).
pub const MAX_SIDE: u32 = 16_384;
/// More damage rectangles than this in one frame collapse into their bounding box: each
/// rectangle is a compositor request, and many small ones cost more than one larger copy.
pub const MAX_DAMAGE_RECTS: usize = 16;

/// CEF event flags (`cef_event_flags_t`) Ferryx forwards with pointer and key input.
pub mod modifiers {
    pub const CAPS_LOCK: u32 = 1 << 0;
    pub const SHIFT: u32 = 1 << 1;
    pub const CONTROL: u32 = 1 << 2;
    pub const ALT: u32 = 1 << 3;
    pub const LEFT_BUTTON: u32 = 1 << 4;
    pub const MIDDLE_BUTTON: u32 = 1 << 5;
    pub const RIGHT_BUTTON: u32 = 1 << 6;
    /// The Super/Meta key.
    pub const COMMAND: u32 = 1 << 7;
    pub const NUM_LOCK: u32 = 1 << 8;
    pub const IS_KEY_PAD: u32 = 1 << 9;
    pub const IS_REPEAT: u32 = 1 << 13;
    /// Every flag above; anything else from the wire is dropped.
    pub const KNOWN: u32 = CAPS_LOCK
        | SHIFT
        | CONTROL
        | ALT
        | LEFT_BUTTON
        | MIDDLE_BUTTON
        | RIGHT_BUTTON
        | COMMAND
        | NUM_LOCK
        | IS_KEY_PAD
        | IS_REPEAT;
}

/// How one shared buffer file is laid out: `slots` frames of `height` rows of `stride` bytes,
/// back to back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferLayout {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub slots: u32,
}

impl BufferLayout {
    /// The layout for `width` x `height` frames, or `None` for an empty or oversized frame.
    pub fn new(width: u32, height: u32, slots: u32) -> Option<Self> {
        if width == 0
            || height == 0
            || width > MAX_SIDE
            || height > MAX_SIDE
            || slots == 0
            || slots > 8
        {
            return None;
        }
        Some(Self {
            width,
            height,
            stride: width * BYTES_PER_PIXEL,
            slots,
        })
    }

    /// A layout read from the wire: its stride must hold a row, and its size must fit in memory.
    pub fn checked(width: u32, height: u32, stride: u32, slots: u32) -> Option<Self> {
        let layout = Self::new(width, height, slots)?;
        (stride >= layout.stride && stride.is_multiple_of(BYTES_PER_PIXEL)).then_some(())?;
        let layout = Self { stride, ..layout };
        layout.total_len_checked()?;
        Some(layout)
    }

    pub fn slot_len(&self) -> usize {
        self.stride as usize * self.height as usize
    }

    fn total_len_checked(&self) -> Option<usize> {
        (self.stride as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(self.slots as usize)
    }

    pub fn total_len(&self) -> usize {
        self.slot_len() * self.slots as usize
    }

    /// Where slot `slot` starts in the file.
    pub fn slot_offset(&self, slot: u32) -> Option<usize> {
        (slot < self.slots).then(|| self.slot_len() * slot as usize)
    }

    pub fn full_rect(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: self.width as i32,
            height: self.height as i32,
        }
    }
}

/// `rect` cut to a `width` x `height` frame; `None` when nothing of it is inside.
pub fn clip(rect: Rect, width: u32, height: u32) -> Option<Rect> {
    let x0 = rect.x.max(0) as i64;
    let y0 = rect.y.max(0) as i64;
    let x1 = (rect.x as i64 + rect.width.max(0) as i64).min(width as i64);
    let y1 = (rect.y as i64 + rect.height.max(0) as i64).min(height as i64);
    (x1 > x0 && y1 > y0).then(|| Rect {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as i32,
        height: (y1 - y0) as i32,
    })
}

/// The smallest rectangle holding every rectangle of `rects`.
pub fn bounding_box(rects: &[Rect]) -> Option<Rect> {
    let mut iter = rects
        .iter()
        .filter(|rect| rect.width > 0 && rect.height > 0);
    let first = iter.next()?;
    let (mut x0, mut y0) = (first.x as i64, first.y as i64);
    let (mut x1, mut y1) = (x0 + first.width as i64, y0 + first.height as i64);
    for rect in iter {
        x0 = x0.min(rect.x as i64);
        y0 = y0.min(rect.y as i64);
        x1 = x1.max(rect.x as i64 + rect.width as i64);
        y1 = y1.max(rect.y as i64 + rect.height as i64);
    }
    Some(Rect {
        x: x0 as i32,
        y: y0 as i32,
        width: (x1 - x0) as i32,
        height: (y1 - y0) as i32,
    })
}

fn contains(outer: &Rect, inner: &Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x as i64 + inner.width as i64 <= outer.x as i64 + outer.width as i64
        && inner.y as i64 + inner.height as i64 <= outer.y as i64 + outer.height as i64
}

/// Damage made usable: clipped to the frame, empty and covered rectangles dropped, and more
/// than [`MAX_DAMAGE_RECTS`] collapsed into their bounding box.
pub fn normalize(rects: &[Rect], width: u32, height: u32) -> Vec<Rect> {
    let mut kept: Vec<Rect> = Vec::with_capacity(rects.len());
    for rect in rects.iter().filter_map(|rect| clip(*rect, width, height)) {
        if kept.iter().any(|existing| contains(existing, &rect)) {
            continue;
        }
        kept.retain(|existing| !contains(&rect, existing));
        kept.push(rect);
    }
    if kept.len() > MAX_DAMAGE_RECTS {
        return bounding_box(&kept).into_iter().collect();
    }
    kept
}

/// Which slots of one buffer are free and which parts of each are out of date.
///
/// A slot holds the frame it was last written with. Every frame painted since then (into
/// another slot, or dropped because none was free) leaves the slot stale where it changed, so
/// the next write into it copies its stale area as well as the new frame's damage.
#[derive(Debug, Clone)]
pub struct SlotDamage {
    width: u32,
    height: u32,
    stale: Vec<Vec<Rect>>,
    busy: Vec<bool>,
    /// The slot written last, which Ferryx shows: not reused while another one is free.
    newest: Option<u32>,
}

impl SlotDamage {
    /// A fresh buffer: every slot free and stale everywhere.
    pub fn new(layout: &BufferLayout) -> Self {
        let full = layout.full_rect();
        Self {
            width: layout.width,
            height: layout.height,
            stale: vec![vec![full]; layout.slots as usize],
            busy: vec![false; layout.slots as usize],
            newest: None,
        }
    }

    /// A free slot to paint into, or `None` while Ferryx holds all of them.
    pub fn acquire(&self) -> Option<u32> {
        (0..self.busy.len() as u32)
            .find(|slot| !self.busy[*slot as usize] && Some(*slot) != self.newest)
            .or_else(|| self.newest.filter(|slot| !self.busy[*slot as usize]))
    }

    /// Writes a frame with `dirty` damage into `slot`: returns what to copy into the slot (its
    /// stale area and the damage), marks the slot busy, and every other slot stale where the
    /// frame changed.
    pub fn write(&mut self, slot: u32, dirty: &[Rect]) -> Vec<Rect> {
        let index = slot as usize;
        let dirty = normalize(dirty, self.width, self.height);
        let mut copy = std::mem::take(&mut self.stale[index]);
        copy.extend_from_slice(&dirty);
        for (other, stale) in self.stale.iter_mut().enumerate() {
            if other != index {
                stale.extend_from_slice(&dirty);
                *stale = normalize(stale, self.width, self.height);
            }
        }
        self.busy[index] = true;
        self.newest = Some(slot);
        normalize(&copy, self.width, self.height)
    }

    /// A frame that found no free slot: every slot is stale where it changed.
    pub fn drop_frame(&mut self, dirty: &[Rect]) {
        for stale in &mut self.stale {
            stale.extend_from_slice(dirty);
            *stale = normalize(stale, self.width, self.height);
        }
    }

    /// Ferryx handed `slot` back. Returns false for a slot this buffer does not have.
    pub fn release(&mut self, slot: u32) -> bool {
        match self.busy.get_mut(slot as usize) {
            Some(busy) => {
                *busy = false;
                true
            }
            None => false,
        }
    }

    pub fn is_busy(&self, slot: u32) -> bool {
        self.busy.get(slot as usize).copied().unwrap_or(false)
    }

    pub fn stale(&self, slot: u32) -> &[Rect] {
        self.stale.get(slot as usize).map_or(&[], Vec::as_slice)
    }
}

/// Damage rectangles as one field: `x,y,w,h` joined by `;`, or `-` for none.
pub(crate) fn rects_field(rects: &[Rect]) -> String {
    if rects.is_empty() {
        return "-".to_string();
    }
    rects
        .iter()
        .map(|rect| format!("{},{},{},{}", rect.x, rect.y, rect.width, rect.height))
        .collect::<Vec<_>>()
        .join(";")
}

pub(crate) fn parse_rects(field: &str) -> Option<Vec<Rect>> {
    if field == "-" {
        return Some(Vec::new());
    }
    field
        .split(';')
        .map(|part| {
            let mut numbers = part.split(',').map(|number| number.parse::<i32>().ok());
            let rect = Rect {
                x: numbers.next()??,
                y: numbers.next()??,
                width: numbers.next()??,
                height: numbers.next()??,
            };
            (numbers.next().is_none() && rect.width >= 0 && rect.height >= 0).then_some(rect)
        })
        .collect()
}

/// A CSS cursor keyword as the engine names a page's cursor: lowercase letters and `-` only.
pub fn is_cursor_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
}

/// A pointer button of [`crate::Command::OsrMouse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    None,
    Left,
    Middle,
    Right,
}

impl MouseButton {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Left => "left",
            Self::Middle => "middle",
            Self::Right => "right",
        }
    }

    pub(crate) fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "none" => Self::None,
            "left" => Self::Left,
            "middle" => Self::Middle,
            "right" => Self::Right,
            _ => return None,
        })
    }
}

/// What a pointer did, for [`crate::Command::OsrMouse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Move,
    Down,
    Up,
    /// The pointer left the pane.
    Leave,
}

impl MouseAction {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Down => "down",
            Self::Up => "up",
            Self::Leave => "leave",
        }
    }

    pub(crate) fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "move" => Self::Move,
            "down" => Self::Down,
            "up" => Self::Up,
            "leave" => Self::Leave,
            _ => return None,
        })
    }
}

/// What a key did, for [`crate::Command::OsrKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// The key went down (CEF `RAWKEYDOWN`).
    Down,
    Up,
    /// The key typed `character` (CEF `CHAR`).
    Char,
}

impl KeyAction {
    pub(crate) fn token(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Up => "up",
            Self::Char => "char",
        }
    }

    pub(crate) fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "down" => Self::Down,
            "up" => Self::Up,
            "char" => Self::Char,
            _ => return None,
        })
    }
}

/// An input-method step for [`crate::Command::OsrIme`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeAction {
    /// The composition is now `text`, with the caret selection `start..end` (UTF-16 units).
    Set { text: String, start: u32, end: u32 },
    /// The composition ended with `text` inserted.
    Commit { text: String },
    /// Keep what is composed and end the composition.
    Finish,
    /// Drop the composition.
    Cancel,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_layout_sizes_its_slots_and_refuses_impossible_frames() {
        let layout = BufferLayout::new(800, 600, SLOT_COUNT).expect("layout");
        assert_eq!(layout.stride, 3200);
        assert_eq!(layout.slot_len(), 3200 * 600);
        assert_eq!(layout.total_len(), 3200 * 600 * 3);
        assert_eq!(layout.slot_offset(2), Some(3200 * 600 * 2));
        assert_eq!(layout.slot_offset(3), None);
        assert_eq!(BufferLayout::new(0, 600, 3), None);
        assert_eq!(BufferLayout::new(800, MAX_SIDE + 1, 3), None);
        assert_eq!(BufferLayout::new(800, 600, 0), None);
        // From the wire: a stride shorter than a row, or not whole pixels, is refused.
        assert_eq!(BufferLayout::checked(800, 600, 3199, 3), None);
        assert_eq!(BufferLayout::checked(800, 600, 3202, 3), None);
        assert_eq!(
            BufferLayout::checked(800, 600, 3328, 3).map(|layout| layout.stride),
            Some(3328)
        );
    }

    #[test]
    fn damage_is_clipped_deduplicated_and_capped() {
        // Outside the frame, or empty: gone. Straddling the edge: cut.
        assert_eq!(
            normalize(&[r(-10, -10, 5, 5), r(10, 10, 0, 4)], 100, 100),
            vec![]
        );
        assert_eq!(
            normalize(&[r(90, -5, 20, 20)], 100, 100),
            vec![r(90, 0, 10, 15)]
        );
        // A rectangle inside another adds nothing, whichever comes first.
        assert_eq!(
            normalize(&[r(0, 0, 50, 50), r(10, 10, 5, 5)], 100, 100),
            vec![r(0, 0, 50, 50)]
        );
        assert_eq!(
            normalize(&[r(10, 10, 5, 5), r(0, 0, 50, 50)], 100, 100),
            vec![r(0, 0, 50, 50)]
        );
        // Too many become their bounding box.
        let many: Vec<Rect> = (0..20).map(|i| r(i * 4, i * 2, 2, 2)).collect();
        assert_eq!(normalize(&many, 200, 200), vec![r(0, 0, 78, 40)]);
        let few: Vec<Rect> = (0..MAX_DAMAGE_RECTS as i32)
            .map(|i| r(i * 4, 0, 2, 2))
            .collect();
        assert_eq!(normalize(&few, 200, 200).len(), MAX_DAMAGE_RECTS);
    }

    #[test]
    fn a_slot_copies_what_changed_since_it_was_last_written() {
        let layout = BufferLayout::new(100, 100, 3).unwrap();
        let full = layout.full_rect();
        let mut slots = SlotDamage::new(&layout);
        // The first write into any slot copies the whole frame.
        let first = slots.acquire().unwrap();
        assert_eq!(slots.write(first, &[r(0, 0, 10, 10)]), vec![full]);
        // The newest slot is not reused while another is free.
        let second = slots.acquire().unwrap();
        assert_ne!(second, first);
        assert_eq!(slots.write(second, &[r(20, 20, 5, 5)]), vec![full]);
        assert!(slots.release(first));
        // `first` missed the second frame: its next write copies that damage too.
        assert_eq!(slots.stale(first), &[r(20, 20, 5, 5)]);
        // The lowest free slot that is not on screen: `first`, not the never-written third.
        let third = slots.acquire().unwrap();
        assert_eq!(third, first);
        assert_eq!(
            slots.write(third, &[r(50, 50, 1, 1)]),
            vec![r(20, 20, 5, 5), r(50, 50, 1, 1)]
        );
    }

    #[test]
    fn frames_without_a_free_slot_leave_every_slot_stale() {
        let layout = BufferLayout::new(100, 100, 2).unwrap();
        let mut slots = SlotDamage::new(&layout);
        let a = slots.acquire().unwrap();
        slots.write(a, &[]);
        let b = slots.acquire().unwrap();
        slots.write(b, &[]);
        assert_eq!(slots.acquire(), None, "Ferryx holds both slots");
        slots.drop_frame(&[r(1, 1, 2, 2)]);
        assert!(slots.release(a));
        assert_eq!(slots.acquire(), Some(a));
        assert_eq!(
            slots.write(a, &[r(5, 5, 1, 1)]),
            vec![r(1, 1, 2, 2), r(5, 5, 1, 1)]
        );
        assert!(slots.stale(b).contains(&r(1, 1, 2, 2)));
        assert!(slots.stale(b).contains(&r(5, 5, 1, 1)));
        assert!(!slots.release(9));
    }

    #[test]
    fn the_newest_slot_is_reused_only_when_nothing_else_is_free() {
        let layout = BufferLayout::new(10, 10, 2).unwrap();
        let mut slots = SlotDamage::new(&layout);
        let a = slots.acquire().unwrap();
        slots.write(a, &[]);
        let b = slots.acquire().unwrap();
        slots.write(b, &[]);
        slots.release(b);
        // `a` is still held, so the newest (released) slot is the only one left.
        assert_eq!(slots.acquire(), Some(b));
    }

    #[test]
    fn damage_fields_round_trip() {
        let rects = vec![r(0, 0, 10, 20), r(-1, 5, 3, 4)];
        assert_eq!(parse_rects(&rects_field(&rects)), Some(rects));
        assert_eq!(parse_rects(&rects_field(&[])), Some(vec![]));
        for bad in ["", "1,2,3", "1,2,3,4,5", "1,2,-3,4", "a,b,c,d", "1,2,3,4;"] {
            assert_eq!(parse_rects(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cursor_names_are_css_keywords() {
        for name in ["default", "pointer", "ew-resize", "not-allowed"] {
            assert!(is_cursor_name(name));
        }
        for name in ["", "Pointer", "url(x)", "a b", "x;y"] {
            assert!(!is_cursor_name(name));
        }
    }
}
