use std::collections::{BTreeMap, VecDeque};
use std::ffi::{c_int, c_void};
use std::ptr;

use fxsh::types::{
    Cell, ClipboardTarget, Color, Cursor, CursorStyle, Delta, Hyperlink, Modes, MouseEncoding,
    MouseMode, Palette, RowData, UiEvent, UiEventKind,
};
use session_core::replica::{
    normalize_size, palette_encoded_len, row_encoded_len, Replica, CURSOR_ENCODED_LEN,
    MODES_ENCODED_LEN,
};

use crate::sys::{self, *};

pub const GRAPHEME_EXTRA_MAX: usize = 32;
pub const TITLE_MAX: usize = 4096;
pub const URI_MAX: usize = 2048;
pub const LINKS_MAX: usize = 1024;
pub const DEFAULT_SCROLLBACK_LINES: usize = 50_000;
pub const DEFAULT_CELL_WIDTH_PX: u32 = 8;
pub const DEFAULT_CELL_HEIGHT_PX: u32 = 16;
/// Kitty image storage limit per screen, in bytes. Same value as
/// `IMAGE_LIMIT` in src-tauri/src/native_terminal/png_decoder.rs (src-tauri does
/// not depend on this crate, so the value is duplicated; keep both equal).
pub const KITTY_IMAGE_STORAGE_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    VtReply(Vec<u8>),
    Ui(UiEventKind),
}

struct Sink {
    effects: Vec<Effect>,
    cols: u16,
    rows: u16,
    cell_width: u32,
    cell_height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The scrollback rows retained before the step are unchanged except for
    /// eviction from the front; `appended` new rows were pushed at the back.
    Appended { evicted: usize, appended: usize },
    /// Scrollback rows were rewritten (§2.3); line_ids must be reassigned.
    Rewritten,
}

/// Result of one incremental scrollback compression step (`ghostty_terminal_compress`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressStep {
    /// Compression cannot free memory on this platform; never schedule it again.
    Unsupported,
    /// More work remains; run another step while the terminal stays idle.
    Pending,
    /// The pass finished; nothing to do until the terminal changes.
    Complete,
}

struct Anchor {
    tracked: Tracked,
    hash: u64,
    y: u32,
}

/// Reusable stack scratch buffers for cell extraction so `read_cell` avoids
/// zero-filling 2 KiB of URI buffer + 256 B of grapheme buffer per cell.
struct CellReadScratch {
    cps: [u32; 64],
    ubuf: [u8; URI_MAX],
}

impl CellReadScratch {
    fn new() -> Self {
        Self {
            cps: [0u32; 64],
            ubuf: [0u8; URI_MAX],
        }
    }
}

pub struct VtEngine {
    term: Terminal,
    render: RenderState,
    row_iter: RowIterator,
    sink: Box<Sink>,
    sb_rows: usize,
    cols: u16,
    rows: u16,
    screen: c_int,
    anchor: Option<Anchor>,
    #[cfg(test)]
    last_screen_rows_read: usize,
}

unsafe impl Send for VtEngine {}

fn check(r: GhosttyResult, what: &str) {
    assert!(r == SUCCESS, "libghostty-vt {what} failed: {r}");
}

unsafe extern "C" fn on_write_pty(_t: Terminal, ud: *mut c_void, data: *const u8, len: usize) {
    if ud.is_null() || data.is_null() || len == 0 {
        return;
    }
    let sink = unsafe { &mut *(ud as *mut Sink) };
    sink.effects.push(Effect::VtReply(
        unsafe { std::slice::from_raw_parts(data, len) }.to_vec(),
    ));
}

unsafe extern "C" fn on_bell(_t: Terminal, ud: *mut c_void) {
    if !ud.is_null() {
        unsafe { &mut *(ud as *mut Sink) }
            .effects
            .push(Effect::Ui(UiEventKind::Bell));
    }
}

unsafe extern "C" fn on_size(_t: Terminal, ud: *mut c_void, out: *mut SizeReport) -> bool {
    if ud.is_null() || out.is_null() {
        return false;
    }
    let sink = unsafe { &*(ud as *const Sink) };
    unsafe {
        *out = SizeReport {
            rows: sink.rows,
            columns: sink.cols,
            cell_width: sink.cell_width,
            cell_height: sink.cell_height,
        }
    };
    true
}

unsafe extern "C" fn on_device_attributes(
    _t: Terminal,
    _ud: *mut c_void,
    out: *mut DeviceAttributes,
) -> bool {
    if out.is_null() {
        return false;
    }
    let da = unsafe { &mut *out };
    da.conformance_level = 62;
    da.features = [0; 64];
    da.features[0] = 22;
    da.features[1] = 52;
    da.num_features = 2;
    da.device_type = 1;
    da.firmware_version = 10;
    da.rom_cartridge = 0;
    da.unit_id = 0;
    true
}

unsafe extern "C" fn on_clipboard_write(_t: Terminal, ud: *mut c_void, w: *const ClipboardWrite) {
    if ud.is_null() || w.is_null() {
        return;
    }
    let write = w;
    let w = unsafe { &*write };
    let target = match w.location {
        CLIPBOARD_SELECTION | CLIPBOARD_PRIMARY => ClipboardTarget::Primary,
        _ => ClipboardTarget::Clipboard,
    };
    let contents = if w.contents.is_null() {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(w.contents, w.contents_len) }
    };
    let text = contents
        .iter()
        .find(|c| c.mime.bytes().starts_with(b"text/plain"))
        .or(contents.first())
        .and_then(|c| std::str::from_utf8(c.data.bytes()).ok());
    let queued = text.is_some();
    if let Some(text) = text {
        unsafe { &mut *(ud as *mut Sink) }
            .effects
            .push(Effect::Ui(UiEventKind::ClipboardWrite {
                target,
                text: text.to_owned(),
            }));
    }
    let reply_end = std::mem::offset_of!(ClipboardWrite, reply)
        + std::mem::size_of::<Option<ClipboardWriteReplyFn>>();
    if w.size < reply_end {
        return;
    }
    if let Some(reply_fn) = w.reply {
        let reply = ClipboardWriteReply {
            size: std::mem::size_of::<ClipboardWriteReply>(),
            result: if queued {
                CLIPBOARD_WRITE_SUCCESS
            } else {
                CLIPBOARD_WRITE_UNSUPPORTED
            },
            remember: false,
        };
        unsafe { reply_fn(write, &reply) };
    }
}

unsafe extern "C" fn on_notification(_t: Terminal, ud: *mut c_void, n: *const DesktopNotification) {
    if ud.is_null() || n.is_null() {
        return;
    }
    let n = unsafe { &*n };
    let cut = |b: &[u8], max: usize| String::from_utf8_lossy(&b[..b.len().min(max)]).into_owned();
    let mut title = cut(n.title.bytes(), 256);
    while title.len() > 256 {
        title.pop();
    }
    let mut body = cut(n.body.bytes(), 4096);
    while body.len() > 4096 {
        body.pop();
    }
    unsafe { &mut *(ud as *mut Sink) }
        .effects
        .push(Effect::Ui(UiEventKind::Notification { title, body }));
}

impl VtEngine {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let (cols, rows) = normalize_size(cols, rows);
        let mut term: Terminal = ptr::null_mut();
        let mut render: RenderState = ptr::null_mut();
        let mut row_iter: RowIterator = ptr::null_mut();
        unsafe {
            check(
                ghostty_terminal_new(ptr::null(), &mut term, cols, rows),
                "terminal_new",
            );
            check(
                ghostty_render_state_new(ptr::null(), &mut render),
                "render_state_new",
            );
            check(
                ghostty_render_state_row_iterator_new(ptr::null(), &mut row_iter),
                "render_state_row_iterator_new",
            );
        }
        let mut sink = Box::new(Sink {
            effects: Vec::new(),
            cols,
            rows,
            cell_width: DEFAULT_CELL_WIDTH_PX,
            cell_height: DEFAULT_CELL_HEIGHT_PX,
        });
        let ud = &mut *sink as *mut Sink as *const c_void;
        unsafe {
            check(ghostty_terminal_set(term, OPT_USERDATA, ud), "set userdata");
            check(
                ghostty_terminal_set(term, OPT_WRITE_PTY, on_write_pty as *const c_void),
                "set write_pty",
            );
            check(
                ghostty_terminal_set(term, OPT_BELL, on_bell as *const c_void),
                "set bell",
            );
            check(
                ghostty_terminal_set(term, OPT_SIZE, on_size as *const c_void),
                "set size",
            );
            check(
                ghostty_terminal_set(
                    term,
                    OPT_DEVICE_ATTRIBUTES,
                    on_device_attributes as *const c_void,
                ),
                "set da",
            );
            check(
                ghostty_terminal_set(
                    term,
                    OPT_CLIPBOARD_WRITE,
                    on_clipboard_write as *const c_void,
                ),
                "set clipboard",
            );
            check(
                ghostty_terminal_set(
                    term,
                    OPT_DESKTOP_NOTIFICATION,
                    on_notification as *const c_void,
                ),
                "set notification",
            );
            check(
                ghostty_terminal_set(term, OPT_SCROLLBACK_MAX_BYTES, ptr::null()),
                "unset scrollback bytes",
            );
            let lines = scrollback_lines;
            check(
                ghostty_terminal_set(
                    term,
                    OPT_SCROLLBACK_MAX_LINES,
                    &lines as *const usize as *const c_void,
                ),
                "set scrollback lines",
            );
            let image_limit: u64 = KITTY_IMAGE_STORAGE_LIMIT;
            check(
                ghostty_terminal_set(
                    term,
                    OPT_KITTY_IMAGE_STORAGE_LIMIT,
                    &image_limit as *const u64 as *const c_void,
                ),
                "set kitty image storage limit",
            );
        }
        let mut e = VtEngine {
            term,
            render,
            row_iter,
            sink,
            sb_rows: 0,
            cols,
            rows,
            screen: 0,
            anchor: None,
            #[cfg(test)]
            last_screen_rows_read: 0,
        };
        e.arm();
        e
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn take_effects(&mut self) -> Vec<Effect> {
        std::mem::take(&mut self.sink.effects)
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Step {
        unsafe { ghostty_terminal_vt_write(self.term, bytes.as_ptr(), bytes.len()) };
        self.observe()
    }

    pub fn cell_metrics(&self) -> (u32, u32) {
        (self.sink.cell_width, self.sink.cell_height)
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Step {
        self.resize_with_cell_metrics(cols, rows, None)
    }

    pub fn resize_with_cell_metrics(
        &mut self,
        cols: u16,
        rows: u16,
        cell_px: Option<(u32, u32)>,
    ) -> Step {
        let (cols, rows) = normalize_size(cols, rows);
        let (cell_width, cell_height) = match cell_px {
            Some((cw, ch)) => (
                if cw == 0 { DEFAULT_CELL_WIDTH_PX } else { cw },
                if ch == 0 { DEFAULT_CELL_HEIGHT_PX } else { ch },
            ),
            None => (self.sink.cell_width, self.sink.cell_height),
        };
        self.sink.cols = cols;
        self.sink.rows = rows;
        self.sink.cell_width = cell_width;
        self.sink.cell_height = cell_height;
        unsafe {
            check(
                ghostty_terminal_resize(self.term, cols, rows, cell_width, cell_height),
                "resize",
            )
        };
        self.observe()
    }

    fn get<T>(&self, key: c_int, out: &mut T) -> GhosttyResult {
        unsafe { ghostty_terminal_get(self.term, key, out as *mut T as *mut c_void) }
    }

    fn get_ok<T: Default>(&self, key: c_int) -> T {
        let mut v = T::default();
        check(self.get(key, &mut v), "terminal_get");
        v
    }

    fn row_hash(&self, tag: c_int, y: u32, cols: u16) -> u64 {
        let mut links = LinkTable::default();
        let row = self.read_row(tag, y, cols, &mut links);
        let mut w = Vec::new();
        fxsh::Codec::enc(&row, &mut w);
        for uri in links.uris.values() {
            w.extend_from_slice(uri.as_bytes());
        }
        xxhash_rust::xxh3::xxh3_64(&w)
    }

    fn arm(&mut self) {
        if let Some(a) = self.anchor.take() {
            unsafe { ghostty_tracked_grid_ref_free(a.tracked) };
        }
        self.sb_rows = self.get_ok(DATA_SCROLLBACK_ROWS);
        self.cols = self.get_ok(DATA_COLS);
        self.rows = self.get_ok(DATA_ROWS);
        self.screen = self.get_ok(DATA_ACTIVE_SCREEN);
        if self.sb_rows == 0 {
            return;
        }
        let y = (self.sb_rows - 1) as u32;
        let mut tracked: Tracked = ptr::null_mut();
        unsafe {
            check(
                ghostty_terminal_grid_ref_track(
                    self.term,
                    Point::new(POINT_HISTORY, 0, y),
                    &mut tracked,
                ),
                "grid_ref_track",
            )
        };
        let hash = self.row_hash(POINT_HISTORY, y, self.cols);
        self.anchor = Some(Anchor { tracked, hash, y });
    }

    /// The P0-3 detector: compare size, active screen, and the position and
    /// content of a tracked reference on the newest scrollback row. It never
    /// misses a rewrite; it may report one that did not happen.
    fn observe(&mut self) -> Step {
        let before = self.sb_rows;
        let (cols, rows, screen): (u16, u16, c_int) = (
            self.get_ok(DATA_COLS),
            self.get_ok(DATA_ROWS),
            self.get_ok(DATA_ACTIVE_SCREEN),
        );
        let sb: usize = self.get_ok(DATA_SCROLLBACK_ROWS);
        let mut keep_anchor_y: Option<u32> = None;
        let step = if cols != self.cols || rows != self.rows || screen != self.screen {
            Step::Rewritten
        } else {
            match &self.anchor {
                None if before == 0 => Step::Appended {
                    evicted: 0,
                    appended: sb,
                },
                None => Step::Rewritten,
                Some(a) => {
                    let mut c = PointCoordinate::default();
                    let live = unsafe { ghostty_tracked_grid_ref_has_value(a.tracked) }
                        && unsafe {
                            ghostty_tracked_grid_ref_point(a.tracked, POINT_HISTORY, &mut c)
                        } == SUCCESS;
                    if !live || c.y > a.y || c.y as usize >= sb {
                        Step::Rewritten
                    } else {
                        let evicted = (a.y - c.y) as usize;
                        if sb + evicted < before
                            || self.row_hash(POINT_HISTORY, c.y, cols) != a.hash
                        {
                            Step::Rewritten
                        } else {
                            let appended = sb + evicted - before;
                            if appended == 0 && sb > 0 && c.y == (sb - 1) as u32 {
                                keep_anchor_y = Some(c.y);
                            }
                            Step::Appended { evicted, appended }
                        }
                    }
                }
            }
        };
        if let Some(y) = keep_anchor_y {
            if let Some(a) = self.anchor.as_mut() {
                a.y = y;
            }
            self.sb_rows = sb;
            return step;
        }
        if matches!(step, Step::Appended { appended: 0, .. })
            && sb == 0
            && self.anchor.is_none()
            && cols == self.cols
            && rows == self.rows
            && screen == self.screen
        {
            return step;
        }
        self.arm();
        step
    }

    fn read_row(&self, tag: c_int, y: u32, cols: u16, links: &mut LinkTable) -> RowData {
        let mut scratch = CellReadScratch::new();
        self.read_row_with_scratch(tag, y, cols, links, &mut scratch)
    }

    fn read_row_with_scratch(
        &self,
        tag: c_int,
        y: u32,
        cols: u16,
        links: &mut LinkTable,
        scratch: &mut CellReadScratch,
    ) -> RowData {
        let mut gref = GridRef::default();
        unsafe {
            check(
                ghostty_terminal_grid_ref(self.term, Point::new(tag, 0, y), &mut gref),
                "grid_ref",
            )
        };
        let mut row: Row = 0;
        unsafe { check(ghostty_grid_ref_row(&gref, &mut row), "grid_ref_row") };
        let mut wrapped = false;
        unsafe {
            check(
                ghostty_row_get(row, ROW_WRAP, &mut wrapped as *mut bool as *mut c_void),
                "row_get wrap",
            )
        };
        let mut cells = Vec::with_capacity(cols as usize);
        for x in 0..cols {
            if x > 0 {
                unsafe {
                    check(
                        ghostty_terminal_grid_ref(self.term, Point::new(tag, x, y), &mut gref),
                        "grid_ref",
                    )
                };
            }
            cells.push(self.read_cell_with_scratch(&gref, links, scratch));
        }
        RowData { wrapped, cells }
    }

    fn read_cell_with_scratch(
        &self,
        gref: &GridRef,
        links: &mut LinkTable,
        scratch: &mut CellReadScratch,
    ) -> Cell {
        let mut raw: sys::Cell = 0;
        unsafe { check(ghostty_grid_ref_cell(gref, &mut raw), "grid_ref_cell") };
        let mut wide: u32 = 0;
        unsafe {
            check(
                ghostty_cell_get(raw, CELL_WIDE, &mut wide as *mut u32 as *mut c_void),
                "cell wide",
            )
        };
        let mut n = 0usize;
        let r = unsafe {
            ghostty_grid_ref_graphemes(gref, scratch.cps.as_mut_ptr(), scratch.cps.len(), &mut n)
        };
        if r == OUT_OF_SPACE {
            n = scratch.cps.len();
        } else {
            check(r, "graphemes");
        }
        let codepoint = if n > 0 { scratch.cps[0] } else { 0 };
        let grapheme_extra = (n > 1).then(|| {
            let mut s = String::new();
            for cp in &scratch.cps[1..n] {
                if let Some(ch) = char::from_u32(*cp) {
                    if s.len() + ch.len_utf8() > GRAPHEME_EXTRA_MAX {
                        break;
                    }
                    s.push(ch);
                }
            }
            s
        });
        let grapheme_extra = grapheme_extra.filter(|s| !s.is_empty());
        let width = match wide {
            WIDE_WIDE => 2,
            WIDE_SPACER_TAIL => 0,
            _ => 1,
        };
        let mut st = Style::default();
        unsafe { check(ghostty_grid_ref_style(gref, &mut st), "grid_ref_style") };
        let mut attrs: u16 = 0;
        let set = |b: bool, bit: u16, a: &mut u16| {
            if b {
                *a |= 1 << bit
            }
        };
        set(st.bold, 0, &mut attrs);
        set(st.faint, 1, &mut attrs);
        set(st.italic, 2, &mut attrs);
        match st.underline {
            0 => {}
            2 => attrs |= 1 << 4,
            3 => attrs |= 1 << 5,
            _ => attrs |= 1 << 3,
        }
        set(st.blink, 6, &mut attrs);
        set(st.inverse, 7, &mut attrs);
        set(st.invisible, 8, &mut attrs);
        set(st.strikethrough, 9, &mut attrs);
        set(st.overline, 10, &mut attrs);
        let mut ulen = 0usize;
        let hr = unsafe {
            ghostty_grid_ref_hyperlink_uri(
                gref,
                scratch.ubuf.as_mut_ptr(),
                scratch.ubuf.len(),
                &mut ulen,
            )
        };
        let hyperlink_id = if hr == SUCCESS && ulen > 0 {
            std::str::from_utf8(&scratch.ubuf[..ulen])
                .ok()
                .map_or(0, |u| links.intern(u))
        } else {
            0
        };
        Cell {
            codepoint,
            grapheme_extra,
            width,
            fg: color(st.fg),
            bg: color(st.bg),
            underline_color: color(st.underline_color),
            attrs,
            hyperlink_id,
        }
    }

    fn mode(&self, m: u16) -> bool {
        let mut mc = ModeConfig {
            mode: m,
            value: false,
        };
        self.get(DATA_MODE, &mut mc) == SUCCESS && mc.value
    }

    fn modes(&self) -> Modes {
        let bits: [(u16, u32); 11] = [
            (dec_mode(1049), 0),
            (dec_mode(1), 1),
            (dec_mode(66), 2),
            (dec_mode(2004), 3),
            (dec_mode(1004), 4),
            (dec_mode(6), 5),
            (dec_mode(7), 6),
            (dec_mode(5), 7),
            (ansi_mode(4), 8),
            (dec_mode(25), 9),
            (dec_mode(2026), 10),
        ];
        let mut flags = 0u32;
        for (m, bit) in bits {
            if self.mode(m) {
                flags |= 1 << bit;
            }
        }
        if self.get_ok::<c_int>(DATA_ACTIVE_SCREEN) == 1 {
            flags |= 1;
        }
        let mouse_mode = if self.mode(dec_mode(1003)) {
            MouseMode::Any
        } else if self.mode(dec_mode(1002)) {
            MouseMode::Button
        } else if self.mode(dec_mode(1000)) {
            MouseMode::Normal
        } else if self.mode(dec_mode(9)) {
            MouseMode::X10
        } else {
            MouseMode::Off
        };
        let mouse_encoding = if self.mode(dec_mode(1016)) {
            MouseEncoding::SgrPixels
        } else if self.mode(dec_mode(1006)) {
            MouseEncoding::Sgr
        } else if self.mode(dec_mode(1015)) {
            MouseEncoding::Urxvt
        } else if self.mode(dec_mode(1005)) {
            MouseEncoding::Utf8
        } else {
            MouseEncoding::Default
        };
        Modes {
            flags,
            mouse_mode,
            mouse_encoding,
        }
    }

    fn rgb(&self, key: c_int, default_key: c_int) -> Color {
        let (mut cur, mut def) = (Rgb::default(), Rgb::default());
        let has = self.get(key, &mut cur) == SUCCESS;
        let has_def = self.get(default_key, &mut def) == SUCCESS;
        match (has, has_def) {
            (true, true) if cur == def => Color::Default,
            (true, _) => Color::Rgb(cur.r, cur.g, cur.b),
            _ => Color::Default,
        }
    }

    fn palette(&self) -> Palette {
        let mut cur = [Rgb::default(); 256];
        let mut def = [Rgb::default(); 256];
        check(self.get(DATA_COLOR_PALETTE, &mut cur), "palette");
        check(
            self.get(DATA_COLOR_PALETTE_DEFAULT, &mut def),
            "palette default",
        );
        let overrides = (0..256usize)
            .filter(|i| cur[*i] != def[*i])
            .map(|i| (i as u8, (cur[i].r, (cur[i].g, cur[i].b))))
            .collect();
        let cursor_color = match self.rgb(DATA_COLOR_CURSOR, DATA_COLOR_CURSOR_DEFAULT) {
            Color::Default => None,
            c => Some(c),
        };
        Palette {
            default_fg: self.rgb(DATA_COLOR_FOREGROUND, DATA_COLOR_FOREGROUND_DEFAULT),
            default_bg: self.rgb(DATA_COLOR_BACKGROUND, DATA_COLOR_BACKGROUND_DEFAULT),
            cursor_color,
            overrides,
        }
    }

    fn cursor_from_render_state(&self) -> Cursor {
        let (mut style, mut visible, mut blinking): (c_int, bool, bool) = (1, true, false);
        unsafe {
            ghostty_render_state_get(
                self.render,
                RS_CURSOR_VISUAL_STYLE,
                &mut style as *mut c_int as *mut c_void,
            );
            ghostty_render_state_get(
                self.render,
                RS_CURSOR_VISIBLE,
                &mut visible as *mut bool as *mut c_void,
            );
            ghostty_render_state_get(
                self.render,
                RS_CURSOR_BLINKING,
                &mut blinking as *mut bool as *mut c_void,
            );
        }
        let style = match style {
            0 => CursorStyle::Bar,
            2 => CursorStyle::Underline,
            _ => CursorStyle::Block,
        };
        let (x, y): (u16, u16) = (self.get_ok(DATA_CURSOR_X), self.get_ok(DATA_CURSOR_Y));
        Cursor {
            row: y.min(self.rows.saturating_sub(1)),
            col: x.min(self.cols.saturating_sub(1)),
            style,
            blinking,
            visible,
        }
    }

    fn cursor(&self) -> Cursor {
        unsafe {
            check(
                ghostty_render_state_update(self.render, self.term),
                "render_state_update",
            )
        };
        self.cursor_from_render_state()
    }

    fn title(&self) -> String {
        let mut s = GString::default();
        if self.get(DATA_TITLE, &mut s) != SUCCESS {
            return String::new();
        }
        let b = s.bytes();
        let mut t = String::from_utf8_lossy(&b[..b.len().min(TITLE_MAX)]).into_owned();
        while t.len() > TITLE_MAX {
            t.pop();
        }
        t
    }

    pub fn read_screen(&self, links: &mut LinkTable) -> ScreenState {
        let mut scratch = CellReadScratch::new();
        let screen = (0..self.rows as u32)
            .map(|y| self.read_row_with_scratch(POINT_ACTIVE, y, self.cols, links, &mut scratch))
            .collect();
        let cursor = self.cursor();
        unsafe {
            check(
                ghostty_render_state_clean(self.render),
                "render_state_clean",
            )
        };
        ScreenState {
            cols: self.cols,
            rows: self.rows,
            screen,
            cursor,
            modes: self.modes(),
            palette: self.palette(),
            title: self.title(),
        }
    }

    /// Incrementally updates `screen` in place using libghostty-vt's dirty row
    /// tracking (`RS_DIRTY` / `RS_ROW_DIRTY`), reading only rows that changed
    /// since the previous `read_screen` or `apply_dirty_screen_rows` call.
    fn apply_dirty_screen_rows(
        &mut self,
        links: &mut LinkTable,
        screen: &mut Vec<RowData>,
        screen_row_bytes: &mut Vec<usize>,
        screen_bytes: &mut usize,
    ) -> (Vec<(u16, RowData)>, Cursor) {
        unsafe {
            check(
                ghostty_render_state_update(self.render, self.term),
                "render_state_update",
            )
        };
        let cursor = self.cursor_from_render_state();
        let mut dirty: c_int = 2;
        unsafe {
            check(
                ghostty_render_state_get(
                    self.render,
                    RS_DIRTY,
                    &mut dirty as *mut c_int as *mut c_void,
                ),
                "render_state_get(dirty)",
            )
        };

        let row_count = self.rows as usize;
        let same_len = screen.len() == row_count && screen_row_bytes.len() == row_count;
        let mut dirty_rows = Vec::new();
        #[cfg(test)]
        let mut rows_read = 0usize;

        if same_len && dirty == 0 {
            // Fast path: Ghostty reports zero dirty rows on the active screen.
        } else if same_len && dirty == 1 {
            let mut row_iter_slot = self.row_iter;
            unsafe {
                check(
                    ghostty_render_state_get(
                        self.render,
                        RS_ROW_ITERATOR,
                        &mut row_iter_slot as *mut RowIterator as *mut c_void,
                    ),
                    "render_state_get(row_iterator)",
                )
            };
            if !row_iter_slot.is_null() {
                self.row_iter = row_iter_slot;
            }
            let mut scratch = CellReadScratch::new();
            let mut y = 0usize;
            while y < row_count
                && unsafe { ghostty_render_state_row_iterator_next(self.row_iter) } != 0
            {
                let mut row_dirty: u8 = 1;
                unsafe {
                    check(
                        ghostty_render_state_row_get(
                            self.row_iter,
                            RS_ROW_DIRTY,
                            &mut row_dirty as *mut u8 as *mut c_void,
                        ),
                        "render_state_row_get(dirty)",
                    )
                };
                if row_dirty != 0 {
                    let new_row = self.read_row_with_scratch(
                        POINT_ACTIVE,
                        y as u32,
                        self.cols,
                        links,
                        &mut scratch,
                    );
                    #[cfg(test)]
                    {
                        rows_read += 1;
                    }
                    if screen[y] != new_row {
                        let new_len = row_encoded_len(&new_row);
                        *screen_bytes = *screen_bytes - screen_row_bytes[y] + new_len;
                        screen_row_bytes[y] = new_len;
                        dirty_rows.push((y as u16, new_row.clone()));
                        screen[y] = new_row;
                    }
                }
                y += 1;
            }
            while y < row_count {
                let new_row = self.read_row_with_scratch(
                    POINT_ACTIVE,
                    y as u32,
                    self.cols,
                    links,
                    &mut scratch,
                );
                #[cfg(test)]
                {
                    rows_read += 1;
                }
                if screen[y] != new_row {
                    let new_len = row_encoded_len(&new_row);
                    *screen_bytes = *screen_bytes - screen_row_bytes[y] + new_len;
                    screen_row_bytes[y] = new_len;
                    dirty_rows.push((y as u16, new_row.clone()));
                    screen[y] = new_row;
                }
                y += 1;
            }
        } else {
            let mut scratch = CellReadScratch::new();
            if same_len {
                for y in 0..row_count {
                    let new_row = self.read_row_with_scratch(
                        POINT_ACTIVE,
                        y as u32,
                        self.cols,
                        links,
                        &mut scratch,
                    );
                    #[cfg(test)]
                    {
                        rows_read += 1;
                    }
                    if screen[y] != new_row {
                        let new_len = row_encoded_len(&new_row);
                        *screen_bytes = *screen_bytes - screen_row_bytes[y] + new_len;
                        screen_row_bytes[y] = new_len;
                        dirty_rows.push((y as u16, new_row.clone()));
                        screen[y] = new_row;
                    }
                }
            } else {
                let mut new_screen = Vec::with_capacity(row_count);
                for y in 0..row_count {
                    let new_row = self.read_row_with_scratch(
                        POINT_ACTIVE,
                        y as u32,
                        self.cols,
                        links,
                        &mut scratch,
                    );
                    #[cfg(test)]
                    {
                        rows_read += 1;
                    }
                    if screen.get(y) != Some(&new_row) {
                        dirty_rows.push((y as u16, new_row.clone()));
                    }
                    new_screen.push(new_row);
                }
                *screen_row_bytes = new_screen.iter().map(row_encoded_len).collect();
                *screen_bytes = screen_row_bytes.iter().sum();
                *screen = new_screen;
            }
        }

        unsafe {
            check(
                ghostty_render_state_clean(self.render),
                "render_state_clean",
            )
        };
        #[cfg(test)]
        {
            self.last_screen_rows_read = rows_read;
        }
        (dirty_rows, cursor)
    }

    pub fn scrollback_rows(&self) -> usize {
        self.sb_rows
    }

    /// Runs one bounded incremental compression step over cold scrollback.
    /// `&mut self` serializes it with every other access, as the header requires.
    /// A failed call reports `Unsupported`, so the caller stops compressing
    /// instead of the session task panicking.
    pub fn compress_step(&mut self) -> CompressStep {
        let mut raw: c_int = COMPRESSION_RESULT_UNSUPPORTED;
        let r =
            unsafe { ghostty_terminal_compress(self.term, COMPRESSION_MODE_INCREMENTAL, &mut raw) };
        if r != SUCCESS {
            // This crate carries no logging dependency; stderr is the host's log.
            eprintln!(
                "WARN ferryx-vt: libghostty-vt compress failed: {r}; idle compression stopped"
            );
            return CompressStep::Unsupported;
        }
        match raw {
            COMPRESSION_RESULT_PENDING => CompressStep::Pending,
            COMPRESSION_RESULT_COMPLETE => CompressStep::Complete,
            _ => CompressStep::Unsupported,
        }
    }

    /// Opaque token that changes whenever compression work may have appeared.
    pub fn compression_activity(&self) -> u64 {
        let mut activity: u64 = 0;
        unsafe {
            check(
                ghostty_terminal_compression_activity(self.term, &mut activity),
                "compression_activity",
            )
        };
        activity
    }

    /// Kitty image storage limit of the active screen in bytes; `None` when
    /// Kitty graphics are disabled at build time.
    pub fn kitty_image_storage_limit(&self) -> Option<u64> {
        let mut limit: u64 = 0;
        let r = unsafe {
            ghostty_terminal_get(
                self.term,
                DATA_KITTY_IMAGE_STORAGE_LIMIT,
                &mut limit as *mut u64 as *mut c_void,
            )
        };
        if r == NO_VALUE {
            return None;
        }
        check(r, "get kitty image storage limit");
        Some(limit)
    }

    pub fn read_scrollback(&self, from: usize, links: &mut LinkTable) -> Vec<RowData> {
        let mut scratch = CellReadScratch::new();
        (from..self.sb_rows)
            .map(|y| {
                self.read_row_with_scratch(POINT_HISTORY, y as u32, self.cols, links, &mut scratch)
            })
            .collect()
    }
}

impl Drop for VtEngine {
    fn drop(&mut self) {
        if let Some(a) = self.anchor.take() {
            unsafe { ghostty_tracked_grid_ref_free(a.tracked) };
        }
        unsafe {
            ghostty_render_state_row_iterator_free(self.row_iter);
            ghostty_render_state_free(self.render);
            ghostty_terminal_free(self.term);
        }
    }
}

fn color(c: StyleColor) -> Color {
    match c.tag {
        STYLE_COLOR_PALETTE => Color::Indexed(unsafe { c.value.palette }),
        STYLE_COLOR_RGB => {
            let v = unsafe { c.value.rgb };
            Color::Rgb(v.r, v.g, v.b)
        }
        _ => Color::Default,
    }
}

pub struct ScreenState {
    pub cols: u16,
    pub rows: u16,
    pub screen: Vec<RowData>,
    pub cursor: Cursor,
    pub modes: Modes,
    pub palette: Palette,
    pub title: String,
}

/// Hyperlink ids for one session incarnation: an id is never reused (§A.1),
/// and at most `LINKS_MAX` URIs are assigned (§2.2); later links are dropped.
#[derive(Default)]
pub struct LinkTable {
    by_uri: BTreeMap<String, u32>,
    pub uris: BTreeMap<u32, String>,
    next: u32,
}

impl LinkTable {
    pub fn intern(&mut self, uri: &str) -> u32 {
        if let Some(id) = self.by_uri.get(uri) {
            return *id;
        }
        if self.uris.len() >= LINKS_MAX {
            return 0;
        }
        self.next += 1;
        self.by_uri.insert(uri.to_owned(), self.next);
        self.uris.insert(self.next, uri.to_owned());
        self.next
    }

    pub fn retain_referenced(&mut self, referenced: &std::collections::BTreeSet<u32>) {
        self.uris.retain(|id, _| referenced.contains(id));
        self.by_uri.retain(|_, id| referenced.contains(id));
    }
}

pub struct HostTerminal {
    pub engine: VtEngine,
    pub replica: Replica,
    pub links: LinkTable,
    next_line_id: u64,
    next_event_id: u64,
    row_bytes: VecDeque<usize>,
    scrollback_bytes: usize,
    screen_row_bytes: Vec<usize>,
    screen_bytes: usize,
    links_bytes: usize,
    trimmed: usize,
}

pub struct Advance {
    pub rewritten: bool,
    pub changed: bool,
    pub delta: Option<Delta>,
    pub vt_replies: Vec<Vec<u8>>,
    pub ui_events: Vec<UiEvent>,
}

struct ScreenDiff {
    cursor: Option<Cursor>,
    modes: Option<Modes>,
    palette: Option<Palette>,
    title: Option<String>,
    dirty_rows: Vec<(u16, RowData)>,
    hyperlinks_added: Vec<Hyperlink>,
}

impl HostTerminal {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let engine = VtEngine::new(cols, rows, scrollback_lines);
        let mut t = HostTerminal {
            replica: Replica::new(engine.cols(), engine.rows()),
            engine,
            links: LinkTable::default(),
            next_line_id: 1,
            next_event_id: 1,
            row_bytes: VecDeque::new(),
            scrollback_bytes: 0,
            screen_row_bytes: Vec::new(),
            screen_bytes: 0,
            links_bytes: 0,
            trimmed: 0,
        };
        t.rebuild(true);
        t
    }

    pub fn next_ui_event_id(&self) -> u64 {
        self.next_event_id
    }

    /// One idle compression step on the engine. Compression changes only the
    /// storage representation, never the replicated state.
    pub fn compress_step(&mut self) -> CompressStep {
        self.engine.compress_step()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Advance {
        let step = self.engine.feed(bytes);
        self.advance(step)
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Advance {
        self.resize_with_cell_metrics(cols, rows, None)
    }

    pub fn resize_with_cell_metrics(
        &mut self,
        cols: u16,
        rows: u16,
        cell_px: Option<(u32, u32)>,
    ) -> Advance {
        let step = self.engine.resize_with_cell_metrics(cols, rows, cell_px);
        self.advance(step)
    }

    pub fn cell_metrics(&self) -> (u32, u32) {
        self.engine.cell_metrics()
    }

    fn advance(&mut self, step: Step) -> Advance {
        let had_scrollback = !self.replica.scrollback.is_empty();
        let mut appended_rows: Vec<(u64, RowData)> = Vec::new();
        let mut evicted_any = false;
        let screen_diff = match step {
            Step::Rewritten => {
                self.rebuild(true);
                None
            }
            Step::Appended { evicted, appended } => {
                let from_trimmed = evicted.min(self.trimmed);
                self.trimmed -= from_trimmed;
                for _ in 0..(evicted - from_trimmed).min(self.replica.scrollback.len()) {
                    self.pop_front_row();
                    evicted_any = true;
                }
                let sb = self.engine.scrollback_rows();
                let from = sb.saturating_sub(appended);
                let rows = self.engine.read_scrollback(from, &mut self.links);
                for row in rows {
                    appended_rows.push((self.next_line_id, row.clone()));
                    self.push_back_row(row);
                }
                if self.replica.scrollback.len() + self.trimmed != sb {
                    self.rebuild(true);
                    None
                } else {
                    Some(self.apply_screen_diff())
                }
            }
        };
        let rewritten = screen_diff.is_none();
        let mut vt_replies = Vec::new();
        let mut ui_events = Vec::new();
        for e in self.engine.take_effects() {
            match e {
                Effect::VtReply(b) => vt_replies.push(b),
                Effect::Ui(kind) => {
                    ui_events.push(UiEvent {
                        event_id: self.next_event_id,
                        kind,
                    });
                    self.next_event_id += 1;
                }
            }
        }
        evicted_any |= self.enforce_limit(&mut appended_rows);
        let delta = screen_diff.map(|diff| {
            let evicted_before = (evicted_any && had_scrollback)
                .then(|| self.replica.first_line_id().unwrap_or(self.next_line_id));
            Delta {
                subscription_id: 0,
                base_revision: 0,
                new_revision: 0,
                size: None,
                cursor: diff.cursor,
                modes: diff.modes,
                palette: diff.palette,
                title: diff.title,
                dirty_rows: diff.dirty_rows,
                hyperlinks_added: diff.hyperlinks_added,
                scrollback_appended: appended_rows,
                scrollback_evicted_before: evicted_before,
                exit_info: None,
                ui_events: ui_events.clone(),
            }
        });
        let changed = rewritten || delta.as_ref().is_some_and(state_changed);
        Advance {
            rewritten,
            changed,
            delta,
            vt_replies,
            ui_events,
        }
    }

    fn apply_screen_diff(&mut self) -> ScreenDiff {
        let (dirty_rows, new_cursor) = self.engine.apply_dirty_screen_rows(
            &mut self.links,
            &mut self.replica.screen,
            &mut self.screen_row_bytes,
            &mut self.screen_bytes,
        );
        let new_modes = self.engine.modes();
        let new_palette = self.engine.palette();
        let new_title = self.engine.title();
        let cursor = (self.replica.cursor != new_cursor).then(|| new_cursor.clone());
        let modes = (self.replica.modes != new_modes).then(|| new_modes.clone());
        let palette = (self.replica.palette != new_palette).then(|| new_palette.clone());
        let title = (self.replica.title != new_title).then(|| new_title.clone());
        self.replica.cols = self.engine.cols();
        self.replica.rows = self.engine.rows();
        self.replica.cursor = new_cursor;
        self.replica.modes = new_modes;
        self.replica.palette = new_palette;
        self.replica.title = new_title;
        if !self.links.uris.is_empty() {
            let referenced = self.replica.referenced_links();
            self.links.retain_referenced(&referenced);
        }
        let hyperlinks_added: Vec<Hyperlink> = self
            .links
            .uris
            .iter()
            .filter(|(id, uri)| self.replica.hyperlinks.get(id) != Some(uri))
            .map(|(id, uri)| Hyperlink {
                id: *id,
                uri: uri.clone(),
            })
            .collect();
        if !hyperlinks_added.is_empty() || self.replica.hyperlinks.len() != self.links.uris.len() {
            self.replica.hyperlinks = self.links.uris.clone();
            self.links_bytes = self.replica.hyperlinks.values().map(|u| 8 + u.len()).sum();
        }
        ScreenDiff {
            cursor,
            modes,
            palette,
            title,
            dirty_rows,
            hyperlinks_added,
        }
    }

    fn push_back_row(&mut self, row: RowData) {
        let n = row_encoded_len(&row) + 8;
        self.row_bytes.push_back(n);
        self.scrollback_bytes += n;
        self.replica.scrollback.push_back((self.next_line_id, row));
        self.next_line_id += 1;
    }

    fn pop_front_row(&mut self) {
        self.replica.scrollback.pop_front();
        if let Some(n) = self.row_bytes.pop_front() {
            self.scrollback_bytes -= n;
        }
    }

    fn non_scrollback_len(&self) -> usize {
        let r = &self.replica;
        256 + self.screen_bytes
            + CURSOR_ENCODED_LEN
            + MODES_ENCODED_LEN
            + palette_encoded_len(&r.palette)
            + 4
            + r.title.len()
            + self.links_bytes
    }

    /// Keeps canonical_encode(S) at or below S_MAX (§2.2) by evicting the
    /// oldest scrollback rows; returns whether any row was evicted.
    fn enforce_limit(&mut self, appended: &mut Vec<(u64, RowData)>) -> bool {
        let limit = session_core::replica::S_MAX;
        let fixed = self.non_scrollback_len();
        let mut evicted = false;
        while fixed + self.scrollback_bytes > limit && !self.replica.scrollback.is_empty() {
            self.pop_front_row();
            self.trimmed += 1;
            evicted = true;
        }
        if evicted {
            let first = self.replica.first_line_id().unwrap_or(self.next_line_id);
            appended.retain(|(id, _)| *id >= first);
        }
        evicted
    }

    fn rebuild(&mut self, scrollback: bool) {
        let s = self.engine.read_screen(&mut self.links);
        if scrollback {
            let rows = self.engine.read_scrollback(0, &mut self.links);
            self.replica.scrollback = VecDeque::new();
            self.row_bytes.clear();
            self.scrollback_bytes = 0;
            self.trimmed = 0;
            for row in rows {
                self.push_back_row(row);
            }
        }
        self.screen_row_bytes = s.screen.iter().map(row_encoded_len).collect();
        self.screen_bytes = self.screen_row_bytes.iter().sum();
        let r = &mut self.replica;
        r.cols = s.cols;
        r.rows = s.rows;
        r.screen = s.screen;
        r.cursor = s.cursor;
        r.modes = s.modes;
        r.palette = s.palette;
        r.title = s.title;
        if !self.links.uris.is_empty() {
            let referenced = r.referenced_links();
            self.links.retain_referenced(&referenced);
        }
        r.hyperlinks = self.links.uris.clone();
        self.links_bytes = r.hyperlinks.values().map(|u| 8 + u.len()).sum();
    }

    pub fn set_exit(&mut self, exit: fxsh::types::ExitInfo) {
        self.replica.exit_info = Some(exit);
    }
}

pub fn state_changed(d: &Delta) -> bool {
    d.size.is_some()
        || d.cursor.is_some()
        || d.modes.is_some()
        || d.palette.is_some()
        || d.title.is_some()
        || !d.dirty_rows.is_empty()
        || !d.hyperlinks_added.is_empty()
        || !d.scrollback_appended.is_empty()
        || d.scrollback_evicted_before.is_some()
        || d.exit_info.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fxsh::Codec;

    fn codec_len<T: Codec>(v: &T) -> usize {
        let mut w = Vec::new();
        v.enc(&mut w);
        w.len()
    }

    fn reference_non_scrollback_len(r: &Replica) -> usize {
        let screen: usize = r.screen.iter().map(codec_len).sum();
        let links: usize = r.hyperlinks.values().map(|u| 8 + u.len()).sum();
        256 + screen
            + codec_len(&r.cursor)
            + codec_len(&r.modes)
            + codec_len(&r.palette)
            + 4
            + r.title.len()
            + links
    }

    #[test]
    fn incremental_non_scrollback_len_and_in_place_diff_match_reference() {
        let mut t = HostTerminal::new(40, 6, 100);
        assert_eq!(
            t.non_scrollback_len(),
            reference_non_scrollback_len(&t.replica)
        );

        let adv =
            t.feed(b"hello \x1b[1;31mworld\x1b[0m\x1b]0;title-1\x07\x1b]4;1;rgb:11/22/33\x1b\\");
        assert!(!adv.rewritten);
        assert!(adv.changed);
        let d = adv.delta.as_ref().expect("delta");
        assert_eq!(d.dirty_rows.len(), 1);
        assert_eq!(d.dirty_rows[0].0, 0);
        assert_eq!(d.title.as_deref(), Some("title-1"));
        assert!(d.palette.is_some());
        assert_eq!(
            t.non_scrollback_len(),
            reference_non_scrollback_len(&t.replica)
        );

        // Unchanged feed produces no dirty rows and preserves exact cached lengths.
        let noop = t.feed(b"");
        assert!(!noop.rewritten);
        assert!(!noop.changed);
        assert!(noop.delta.as_ref().unwrap().dirty_rows.is_empty());
        assert_eq!(
            t.non_scrollback_len(),
            reference_non_scrollback_len(&t.replica)
        );

        // Hyperlinks add and then clear on rewrite.
        t.feed(b"\r\n\x1b]8;;https://ex.com/test\x1b\\click\x1b]8;;\x1b\\");
        assert_eq!(
            t.non_scrollback_len(),
            reference_non_scrollback_len(&t.replica)
        );

        let resized = t.resize(50, 8);
        assert!(resized.rewritten);
        assert_eq!(
            t.non_scrollback_len(),
            reference_non_scrollback_len(&t.replica)
        );
    }

    #[test]
    fn resize_uses_caller_cell_metrics_and_defaults_when_omitted() {
        let mut t = HostTerminal::new(80, 24, 100);
        assert_eq!(
            t.cell_metrics(),
            (DEFAULT_CELL_WIDTH_PX, DEFAULT_CELL_HEIGHT_PX)
        );

        // CSI 16 t queries cell size in pixels: response is CSI 6 ; height ; width t.
        let default_reply = t.feed(b"\x1b[16t");
        assert_eq!(default_reply.vt_replies, vec![b"\x1b[6;16;8t".to_vec()]);

        // Caller-provided cell metrics propagate to ghostty_terminal_resize and size reports.
        let _ = t.resize_with_cell_metrics(100, 30, Some((11, 22)));
        assert_eq!(t.cell_metrics(), (11, 22));
        let custom_reply = t.feed(b"\x1b[16t");
        assert_eq!(custom_reply.vt_replies, vec![b"\x1b[6;22;11t".to_vec()]);

        // Omitting cell metrics on subsequent resize preserves the active metrics.
        let _ = t.resize(90, 25);
        assert_eq!(t.cell_metrics(), (11, 22));

        // Zero cell metrics safely fall back to defaults (8, 16).
        let _ = t.resize_with_cell_metrics(80, 24, Some((0, 0)));
        assert_eq!(t.cell_metrics(), (8, 16));
    }

    #[test]
    fn dirty_row_fast_path_reads_only_changed_rows_and_matches_full_screen() {
        let mut t = HostTerminal::new(80, 24, 200);
        // No-op feed must read zero screen rows.
        let noop = t.feed(b"");
        assert!(!noop.changed);
        assert_eq!(t.engine.last_screen_rows_read, 0);

        // Single-line update on 24-row screen should read far fewer than all 24 rows.
        let adv = t.feed(b"hello world");
        assert!(adv.changed);
        assert!(
            t.engine.last_screen_rows_read <= 2,
            "expected <= 2 dirty rows read, got {}",
            t.engine.last_screen_rows_read
        );

        // Verify exact parity with a fresh full read_screen across hyperlinks, CJK, graphemes,
        // scrolling, alt-screen switch, and resize.
        let sequences: &[&[u8]] = &[
            b"\r\n\x1b]8;;https://example.com/a\x1b\\link-a\x1b]8;;\x1b\\ e\xcc\x81 \xe6\x9d\xb1\xe4\xba\xac",
            b"\x1b[5;10Hrow5-edit",
            b"\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\n\r\nscrolled-line",
            b"\x1b[?1049halt-screen-content",
            b"\x1b[?1049lback-to-primary",
        ];
        for seq in sequences {
            let _ = t.feed(seq);
            let mut full_links = LinkTable::default();
            let full = t.engine.read_screen(&mut full_links);
            assert_eq!(t.replica.screen.len(), full.screen.len());
            for (y, (inc_row, full_row)) in
                t.replica.screen.iter().zip(full.screen.iter()).enumerate()
            {
                assert_eq!(inc_row.wrapped, full_row.wrapped, "row {y} wrap mismatch");
                assert_eq!(
                    inc_row.cells.len(),
                    full_row.cells.len(),
                    "row {y} col count mismatch"
                );
                for (x, (ic, fc)) in inc_row.cells.iter().zip(full_row.cells.iter()).enumerate() {
                    assert_eq!(ic.codepoint, fc.codepoint, "({x},{y}) codepoint mismatch");
                    assert_eq!(
                        ic.grapheme_extra, fc.grapheme_extra,
                        "({x},{y}) grapheme mismatch"
                    );
                    assert_eq!(ic.width, fc.width, "({x},{y}) width mismatch");
                    assert_eq!(ic.fg, fc.fg, "({x},{y}) fg mismatch");
                    assert_eq!(ic.bg, fc.bg, "({x},{y}) bg mismatch");
                    assert_eq!(ic.attrs, fc.attrs, "({x},{y}) attrs mismatch");
                    assert_eq!(
                        t.links.uris.get(&ic.hyperlink_id),
                        full_links.uris.get(&fc.hyperlink_id),
                        "({x},{y}) hyperlink URI mismatch"
                    );
                }
            }
            assert_eq!(
                t.non_scrollback_len(),
                reference_non_scrollback_len(&t.replica)
            );
        }
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_host_terminal_feed() {
        let mut t = HostTerminal::new(240, 80, 1000);
        // Prime scrollback so anchor observe() path is active.
        for i in 0..100 {
            t.feed(format!("bootstrap line {i}\r\n").as_bytes());
        }
        let iters = 500usize;
        let t0 = std::time::Instant::now();
        for i in 0..iters {
            let chunk = format!("\x1b[1;1Htick {i:04} status=ok");
            let adv = t.feed(chunk.as_bytes());
            assert!(adv.changed);
        }
        let elapsed = t0.elapsed();
        println!(
            "10WH_BENCH host_terminal_feed grid=240x80 iters={} total_ms={:.2} per_iter_us={:.1}",
            iters,
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / iters as f64
        );
    }
}
