//! Native terminal instance implementation.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::Ordering;

use super::bell::TerminalContext;
use super::color::ColorRgb;
use super::compression::{CompressionStep, MemoryUsage};
use super::cursor::CursorState;
use super::engine::TerminalEngine;
use super::error::NativeTerminalError;
use super::guards::{RenderPassHandles, SelectionGestureGuard};
use super::key::KeyEvent;
use super::key_encoder::{encode_key_event, encode_key_event_with_option_as_alt};
use super::lifecycle::{create_native_terminal, teardown_native_terminal};
use super::mouse::MouseEvent;
use super::mouse_encoder::encode_mouse_event;
use super::paste::{
    bracketed_paste_enabled, encode_paste, encode_paste_with_override, paste_is_safe,
};
use super::queries::{
    query_cols, query_cursor_position, query_cursor_state, query_default_background,
    query_default_cursor_color, query_default_foreground, query_is_alternate_screen,
    query_mouse_tracking_enabled, query_palette, query_pwd, query_rows, query_scrollback_rows,
    query_title, query_total_rows,
};
use super::render_pass::capture_render_snapshot;
use super::search::{search_grid, search_with_ghostty};
use super::selection;
use super::selection::{
    apply_mouse_gesture, clear_selection, create_selection_gesture, has_selection, line_text_at,
    line_wrap_at, reset_selection_gesture, select_all, select_line_at, select_word_at,
    selection_range, selection_text,
};
use super::snapshot::RenderSnapshot;
use super::sys::ffi::{
    ghostty_terminal_compress, ghostty_terminal_compression_activity, ghostty_terminal_get,
    ghostty_terminal_reset, ghostty_terminal_resize, ghostty_terminal_set,
    ghostty_terminal_vt_write,
};
use super::sys::kitty::{ghostty_kitty_graphics_animation_tick, Graphics, GRAPHICS};
use super::sys::types::{
    GhosttyColorRgb, GhosttyString, GhosttyTerminalImpl, GhosttyTerminalMemoryUsage,
    GhosttyTerminalModeConfig, GHOSTTY_MODE_SYNCHRONIZED_OUTPUT, GHOSTTY_NO_VALUE,
    GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL, GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE,
    GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING, GHOSTTY_TERMINAL_COMPRESSION_RESULT_UNSUPPORTED,
    GHOSTTY_TERMINAL_DATA_MEMORY_USAGE, GHOSTTY_TERMINAL_DATA_MODE,
    GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND, GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
    GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND, GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
    GHOSTTY_TERMINAL_OPT_MODE, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
    GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES, GHOSTTY_TERMINAL_OPT_TITLE,
};
use super::viewport::{query_scrollbar, scroll_viewport, ScrollViewport, ScrollbarState};
use ferryx_terminal_types::preferences::TerminalThemeColors;

/// Shortest spacing between two animation redraws: one frame at 120 Hz, as kitty_graphics.h
/// ("Animation", step 2) recommends. Playback advances at most one frame per tick anyway.
const MIN_ANIMATION_FRAME_MS: u64 = 8;

/// Converts the next due frame `next_ms` (on the terminal's animation clock that started at
/// `epoch`) into a pump deadline no sooner than one minimum frame interval after `now_ms`.
/// `None` only if the due time is beyond what `Instant` can represent.
fn clamp_animation_deadline(
    epoch: std::time::Instant,
    now_ms: u64,
    next_ms: u64,
) -> Option<tokio::time::Instant> {
    let due_ms = next_ms.max(now_ms.saturating_add(MIN_ANIMATION_FRAME_MS));
    epoch
        .checked_add(std::time::Duration::from_millis(due_ms))
        .map(tokio::time::Instant::from_std)
}

const ONE_DARK_DEFAULTS: [&str; 16] = [
    "#1d1f21", "#cc6666", "#b5bd68", "#f0c674", "#81a2be", "#b294bb", "#8abeb7", "#c5c8c6",
    "#666666", "#d54e53", "#b9ca4a", "#e7c547", "#7aa6da", "#c397d8", "#70c0b1", "#eaeaea",
];

pub(crate) fn full_palette(theme: &TerminalThemeColors) -> [ColorRgb; 256] {
    let mut palette = [ColorRgb::default(); 256];

    let named = [
        &theme.black,
        &theme.red,
        &theme.green,
        &theme.yellow,
        &theme.blue,
        &theme.magenta,
        &theme.cyan,
        &theme.white,
        &theme.bright_black,
        &theme.bright_red,
        &theme.bright_green,
        &theme.bright_yellow,
        &theme.bright_blue,
        &theme.bright_magenta,
        &theme.bright_cyan,
        &theme.bright_white,
    ];

    for (i, color_str) in named.iter().enumerate() {
        palette[i] = ColorRgb::from_hex(color_str)
            .or_else(|| ColorRgb::from_hex(ONE_DARK_DEFAULTS[i]))
            .unwrap_or_default();
    }

    let mut idx = 16;
    for r in 0..6u8 {
        for g in 0..6u8 {
            for b in 0..6u8 {
                palette[idx] = ColorRgb::new(
                    if r == 0 { 0 } else { r * 40 + 55 },
                    if g == 0 { 0 } else { g * 40 + 55 },
                    if b == 0 { 0 } else { b * 40 + 55 },
                );
                idx += 1;
            }
        }
    }

    for (i, color) in palette.iter_mut().enumerate().skip(232) {
        let gray = ((i - 232) as u8) * 10 + 8;
        *color = ColorRgb::new(gray, gray, gray);
    }

    for &(override_idx, ref hex) in &theme.palette_overrides {
        if let Some(color) = ColorRgb::from_hex(hex) {
            palette[override_idx as usize] = color;
        }
    }

    palette
}

/// A Rust-owned virtual terminal instance backed by `libghostty-vt`.
///
/// Implements `TerminalEngine`. Access to a single terminal must be serialized.
pub struct NativeTerminal {
    handle: NonNull<GhosttyTerminalImpl>,
    context: Box<TerminalContext>,
    gesture: SelectionGestureGuard,
    render_handles: parking_lot::Mutex<Option<RenderPassHandles>>,
    image_cache: std::cell::RefCell<super::images::ImageCache>,
    synchronized_output_deadline: Option<tokio::time::Instant>,
    /// Start of this terminal's monotonic Kitty animation clock. libghostty requires one clock
    /// with one starting point for the terminal's whole lifetime.
    animation_epoch: std::time::Instant,
    /// When the next Kitty animation frame is due, from the last tick; `None` when nothing plays.
    animation_deadline: std::cell::Cell<Option<tokio::time::Instant>>,
    /// Monotonic count of primary-screen rows dropped from the top of the screen
    /// (scrollback pruning or erasure) since this terminal was created.
    scrollback_pruned_rows: u64,
}

// SAFETY: Category: Thread Transfer Safety.
// Invariant: NativeTerminal owns its GhosttyTerminalImpl handle and pinned heap context exclusively.
// All access across threads is serialized by Mutex or ownership transfer. No thread-local C state is used.
unsafe impl Send for NativeTerminal {}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Test-only libghostty instance counter: terminals created on this thread.
    static CREATED_ON_THREAD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only: how many libghostty terminals were created on the calling thread so far. A
/// current-thread test reads it before and after a scenario to count the engines it built.
#[cfg(any(test, feature = "test-support"))]
pub fn instances_created_on_this_thread() -> usize {
    CREATED_ON_THREAD.with(std::cell::Cell::get)
}

impl Drop for NativeTerminal {
    fn drop(&mut self) {
        // CRITICAL: Free cached render handles before tearing down the terminal,
        // because RenderState holds state derived from the terminal's pages.
        self.render_handles.get_mut().take();
        self.gesture.free_with_terminal(self.handle.as_ptr());
        teardown_native_terminal(self.handle);
    }
}

impl NativeTerminal {
    pub fn shared_grid_snapshot(
        &self,
    ) -> Result<super::render_pass::SharedRenderSnapshot, NativeTerminalError> {
        let mut handles = self.render_handles.lock();
        super::render_pass::capture_shared_render_snapshot(self.handle.as_ptr(), &mut handles)
    }

    /// Creates a new native virtual terminal with the specified cell dimensions.
    pub fn new(cols: u16, rows: u16) -> Result<Self, NativeTerminalError> {
        let (handle, context) = create_native_terminal(cols, rows)?;
        #[cfg(any(test, feature = "test-support"))]
        CREATED_ON_THREAD.with(|created| created.set(created.get() + 1));
        let gesture = match create_selection_gesture() {
            Ok(g) => g,
            Err(e) => {
                teardown_native_terminal(handle);
                return Err(e);
            }
        };
        Ok(Self {
            handle,
            context,
            gesture,
            render_handles: parking_lot::Mutex::new(None),
            image_cache: Default::default(),
            synchronized_output_deadline: None,
            animation_epoch: std::time::Instant::now(),
            animation_deadline: std::cell::Cell::new(None),
            scrollback_pruned_rows: 0,
        })
    }

    pub fn set_pty_write_sender(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<super::bell::PtyWriteRecord>,
    ) {
        let mut guard = self.context.pty_write_tx.lock();
        let mut buffer = self.context.write_pty_buffer.lock();
        if !buffer.is_empty() {
            let drained = std::mem::take(&mut *buffer);
            for record in drained {
                let _ = tx.send(record);
            }
        }
        *guard = Some(tx);
    }

    /// Sets the authoritative remote generation for tagging outbound VT query responses.
    pub fn set_remote_generation(&self, generation: Option<u64>) {
        *self.context.remote_generation.lock() = generation;
    }

    /// Suppresses or resumes PTY writes from VT callbacks (used during historical replay and Lagged recovery).
    pub fn set_pty_writes_suppressed(&self, suppressed: bool) {
        self.context
            .pty_writes_suppressed
            .store(suppressed, Ordering::Release);
    }

    /// Drains and discards buffered PTY writes without delivering them.
    ///
    /// Used when re-attaching an existing session: the buffer then holds stale VT
    /// responses produced by re-emulating scrollback, which must not be echoed
    /// into the live process.
    pub fn discard_buffered_pty_writes(&self) {
        self.context.write_pty_buffer.lock().clear();
    }

    /// Returns a copy of currently buffered PTY writes (for inspection and tests).
    pub fn buffered_pty_writes(&self) -> Vec<super::bell::PtyWriteRecord> {
        self.context.write_pty_buffer.lock().clone()
    }

    /// Returns the working directory reported by the shell via OSC 7, OSC 9;9, or OSC 1337,
    /// parsed by libghostty-vt without a second parser. Returns `None` when none has been reported.
    pub fn pwd(&self) -> Result<Option<String>, NativeTerminalError> {
        query_pwd(self.handle)
    }

    /// Parses a raw OSC 7 (`file://host/path`) or OSC 9;9 (`C:\path` / `/path`) PWD report into
    /// a host filesystem path, decoding percent-escapes, rejecting foreign `file://` host
    /// authorities (e.g. SSH/container sessions), and accepting only native-OS absolute paths.
    pub fn parse_osc_pwd(raw: &str) -> Option<std::path::PathBuf> {
        Self::parse_osc_pwd_for_host(raw, local_machine_hostname(), cfg!(windows))
    }

    pub fn parse_osc_pwd_for_host(
        raw: &str,
        local_hostname: Option<&str>,
        windows_host: bool,
    ) -> Option<std::path::PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let body = if trimmed
            .as_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"file://"))
        {
            let rest = &trimmed[7..];
            let slash = rest.find('/')?;
            let host_part = &rest[..slash];
            if !osc_pwd_host_is_local(host_part, local_hostname) {
                return None;
            }
            let path_part = &rest[slash..];
            percent_decode_utf8(path_part)?
        } else {
            trimmed.to_string()
        };
        let bytes = body.as_bytes();
        // `file://host/C:/Users/foo` -> `C:\Users\foo` (Windows only)
        if bytes.len() >= 3
            && bytes[0] == b'/'
            && bytes[1].is_ascii_alphabetic()
            && bytes[2] == b':'
            && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
        {
            if !windows_host {
                return None;
            }
            let drive_path = &body[1..];
            return Some(std::path::PathBuf::from(drive_path.replace('/', "\\")));
        }
        // Bare Windows drive path (`C:\Users\foo`, `C:/Users/foo`, `C:`) or UNC (`\\server\share`)
        let is_drive_abs = bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\');
        let is_unc = body.starts_with(r"\\");
        if is_drive_abs || is_unc {
            if !windows_host {
                return None;
            }
            return Some(std::path::PathBuf::from(body.replace('/', "\\")));
        }
        if body.starts_with('/') {
            if windows_host {
                return None;
            }
            return Some(std::path::PathBuf::from(body));
        }
        None
    }

    /// Opts this terminal into OSC 7501 program status reports, OSC 133 prompt starts and
    /// full-reset events, delivered synchronously to `sink` from inside `feed`.
    ///
    /// Off by default. Once enabled, libghostty answers the `OSC 7501 ; ?` support query
    /// through the PTY write path, so enable it on exactly one engine per PTY. Calling it
    /// again replaces the sink.
    pub fn enable_program_status(
        &mut self,
        sink: impl FnMut(super::program_status::ProgramStatusEvent) + Send + 'static,
    ) -> Result<(), NativeTerminalError> {
        super::program_status::register(self.handle, &self.context, Box::new(sink))
    }

    /// Drops every program status event while `muted` (for seed and gap replay). The support
    /// query reply is governed by `set_pty_writes_suppressed`, not by this flag.
    pub fn set_program_status_muted(&self, muted: bool) {
        self.context
            .program_status_muted
            .store(muted, Ordering::Release);
    }

    /// Suppresses BEL (0x07) and OSC 9/777 desktop notification callbacks while `muted`
    /// (for history, snapshot, seed, and gap replay).
    pub fn set_bell_and_notify_muted(&self, muted: bool) {
        self.context
            .bell_and_notify_muted
            .store(muted, Ordering::Release);
    }

    /// Drains pending OSC 9/777 desktop notifications captured by callbacks, oldest first.
    pub fn take_desktop_notifications(&self) -> Vec<super::bell::DesktopNotificationEvent> {
        std::mem::take(&mut *self.context.desktop_notifications.lock())
    }

    /// Drains and discards any BEL counts and OSC 9/777 desktop notifications accumulated so far.
    pub fn discard_bell_and_notifications(&self) {
        self.context.bell_counter.store(0, Ordering::Release);
        self.context.desktop_notifications.lock().clear();
    }

    /// While PTY writes are suppressed, keeps OSC 7501 support query replies for
    /// [`Self::take_program_status_replies`] instead of dropping them. Every other write stays
    /// suppressed, so an engine that is not the client can answer this one query alone.
    pub fn set_program_status_reply_capture(&self, capture: bool) {
        self.context
            .program_status_reply_capture
            .store(capture, Ordering::Release);
    }

    /// While PTY writes are suppressed, captures all VT query replies (such as DSR/CPR, DA,
    /// DECRQM) for [`Self::take_program_status_replies`] instead of dropping them. Used by the
    /// daemon's screen mirror when no native terminal surface owns query replies for the session.
    pub fn set_vt_query_reply_capture(&self, capture: bool) {
        self.context
            .vt_query_reply_capture
            .store(capture, Ordering::Release);
    }

    /// Drains the captured query replies kept since the last call, oldest first.
    pub fn take_program_status_replies(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.context.program_status_replies.lock())
    }

    /// Sends the unsolicited DEC 2031 color scheme report for `appearance` when the running
    /// program enabled mode 2031, through the same PTY write path VT query replies use.
    ///
    /// Returns whether a report was queued. Nothing is written when mode 2031 is off or while PTY
    /// writes are suppressed (history replay, Lagged recovery).
    pub fn report_color_scheme_change(
        &self,
        appearance: ferryx_terminal_types::preferences::TerminalAppearance,
    ) -> Result<bool, NativeTerminalError> {
        if !super::queries::query_dec_mode_enabled(
            self.handle,
            super::sys::constants::GHOSTTY_MODE_COLOR_SCHEME_REPORT,
        )? {
            return Ok(false);
        }
        let report = super::bell::encode_color_scheme_report(appearance)?;
        Ok(super::bell::queue_pty_write(&self.context, report))
    }

    pub fn synchronized_output_enabled(&self) -> Result<bool, NativeTerminalError> {
        let mut config = GhosttyTerminalModeConfig {
            mode: GHOSTTY_MODE_SYNCHRONIZED_OUTPUT,
            value: false,
        };
        // SAFETY: The owned terminal is live; the initialized in/out struct matches the C mode ABI.
        let result = unsafe {
            ghostty_terminal_get(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_DATA_MODE,
                &mut config as *mut GhosttyTerminalModeConfig as *mut c_void,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_get(ModeSynchronizedOutput)")?;
        Ok(config.value)
    }

    pub fn synchronized_output_deadline(&self) -> Option<tokio::time::Instant> {
        self.synchronized_output_deadline
    }

    /// Advances every playing Kitty animation to the frame due at `now_ms` (milliseconds on
    /// this terminal's animation clock) and returns when the next frame is due on the same
    /// clock, or `None` when nothing is playing.
    ///
    /// The call mutates the image storage and invalidates every image handle; `render_snapshot`
    /// looks images up again on each capture, so no handle outlives this call.
    pub fn animation_tick(&self, now_ms: u64) -> Result<Option<u64>, NativeTerminalError> {
        let mut graphics: Graphics = std::ptr::null_mut();
        // SAFETY: The owned terminal is live and accessed exclusively; the out pointer has the
        // header-documented GhosttyKittyGraphics * type.
        let result = unsafe {
            ghostty_terminal_get(
                self.handle.as_ptr(),
                GRAPHICS,
                (&mut graphics as *mut Graphics).cast(),
            )
        };
        if result == GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        NativeTerminalError::from_c_result(result, "ghostty_terminal_get(KittyGraphics)")?;
        let mut next_ms = 0u64;
        // SAFETY: `graphics` was just read from the live terminal and `next_ms` is a valid u64
        // out pointer that the call writes only on success.
        let result =
            unsafe { ghostty_kitty_graphics_animation_tick(graphics, now_ms, &mut next_ms) };
        if result == GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        NativeTerminalError::from_c_result(result, "ghostty_kitty_graphics_animation_tick")?;
        Ok(Some(next_ms))
    }

    /// Ticks Kitty animations for a frame about to be drawn and records when the next frame is
    /// due. Skipped while the image storage holds no image. Returns `true` when this tick armed
    /// a deadline that was not armed before, so a pump that is not waiting on one must re-read.
    pub fn advance_animations(&self) -> Result<bool, NativeTerminalError> {
        let was_armed = self.animation_deadline.get().is_some();
        if !super::images::kitty_storage_in_use(self.handle.as_ptr())? {
            self.animation_deadline.set(None);
            return Ok(false);
        }
        let now_ms = u64::try_from(self.animation_epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
        let deadline = self
            .animation_tick(now_ms)?
            .and_then(|next_ms| clamp_animation_deadline(self.animation_epoch, now_ms, next_ms));
        self.animation_deadline.set(deadline);
        Ok(!was_armed && deadline.is_some())
    }

    /// When the next Kitty animation frame is due, as recorded by the last tick.
    pub fn animation_deadline(&self) -> Option<tokio::time::Instant> {
        self.animation_deadline.get()
    }

    /// Forgets a deadline that is due at `now`, so a wakeup that cannot redraw (no layout yet)
    /// does not fire again immediately. The next tick arms a fresh one.
    pub fn clear_due_animation_deadline(&self, now: tokio::time::Instant) {
        if self
            .animation_deadline
            .get()
            .is_some_and(|deadline| deadline <= now)
        {
            self.animation_deadline.set(None);
        }
    }

    /// Forgets the animation deadline of a pane that cannot show it (detached or occluded), so
    /// the first tick after it becomes visible again counts as newly armed and wakes the pump.
    pub fn forget_animation_deadline(&self) {
        self.animation_deadline.set(None);
    }

    pub fn expire_synchronized_output(
        &mut self,
        now: tokio::time::Instant,
    ) -> Result<bool, NativeTerminalError> {
        if self
            .synchronized_output_deadline
            .is_none_or(|deadline| now < deadline)
        {
            return Ok(false);
        }
        self.finish_synchronized_output()?;
        Ok(true)
    }

    pub fn finish_synchronized_output(&mut self) -> Result<(), NativeTerminalError> {
        self.set_synchronized_output(false)?;
        self.synchronized_output_deadline = None;
        Ok(())
    }

    fn set_synchronized_output(&mut self, enabled: bool) -> Result<(), NativeTerminalError> {
        let config = GhosttyTerminalModeConfig {
            mode: GHOSTTY_MODE_SYNCHRONIZED_OUTPUT,
            value: enabled,
        };
        // SAFETY: The live terminal borrows the initialized C mode struct only for this call.
        let result = unsafe {
            ghostty_terminal_set(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_OPT_MODE,
                &config as *const GhosttyTerminalModeConfig as *const c_void,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_set(ModeSynchronizedOutput)")
    }

    /// Handles a selection gesture mouse event (press, drag, release) when mouse tracking is disabled.
    pub fn handle_mouse_gesture(&mut self, event: &MouseEvent) -> Result<(), NativeTerminalError> {
        apply_mouse_gesture(self.handle, &self.gesture, event)
    }

    fn set_color_option(
        &mut self,
        option: i32,
        color: ColorRgb,
        context: &'static str,
    ) -> Result<(), NativeTerminalError> {
        let raw = GhosttyColorRgb::from(color);
        // SAFETY: Category: Foreign Option Configuration.
        // Invariant: raw matches GhosttyColorRgb and is borrowed only for the synchronous set call.
        let result = unsafe {
            ghostty_terminal_set(
                self.handle.as_ptr(),
                option,
                &raw as *const GhosttyColorRgb as *const c_void,
            )
        };
        NativeTerminalError::from_c_result(result, context)
    }

    pub fn set_default_foreground(&mut self, color: ColorRgb) -> Result<(), NativeTerminalError> {
        self.set_color_option(
            GHOSTTY_TERMINAL_OPT_COLOR_FOREGROUND,
            color,
            "ghostty_terminal_set(ColorForeground)",
        )
    }

    pub fn set_default_background(&mut self, color: ColorRgb) -> Result<(), NativeTerminalError> {
        self.set_color_option(
            GHOSTTY_TERMINAL_OPT_COLOR_BACKGROUND,
            color,
            "ghostty_terminal_set(ColorBackground)",
        )
    }

    pub fn set_default_cursor_color(&mut self, color: ColorRgb) -> Result<(), NativeTerminalError> {
        self.set_color_option(
            GHOSTTY_TERMINAL_OPT_COLOR_CURSOR,
            color,
            "ghostty_terminal_set(ColorCursor)",
        )
    }

    pub fn set_palette(&mut self, palette: [ColorRgb; 256]) -> Result<(), NativeTerminalError> {
        let raw = palette.map(GhosttyColorRgb::from);
        // SAFETY: Category: Foreign Array Option Configuration.
        // Invariant: raw is a contiguous array of exactly 256 GhosttyColorRgb values borrowed synchronously.
        let result = unsafe {
            ghostty_terminal_set(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_OPT_COLOR_PALETTE,
                raw.as_ptr() as *const c_void,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_set(ColorPalette)")
    }

    pub fn apply_theme_preferences(
        &mut self,
        theme: &TerminalThemeColors,
    ) -> Result<(), NativeTerminalError> {
        if let Some(fg) = ColorRgb::from_hex(&theme.foreground) {
            self.set_default_foreground(fg)?;
        }
        if let Some(bg) = ColorRgb::from_hex(&theme.background) {
            self.set_default_background(bg)?;
        }
        if let Some(cursor) = ColorRgb::from_hex(&theme.cursor) {
            self.set_default_cursor_color(cursor)?;
        }
        self.set_palette(full_palette(theme))
    }

    /// Update maximum physical scrollback lines retained in memory.
    pub fn set_scrollback_limit_lines(
        &mut self,
        limit_lines: Option<usize>,
    ) -> Result<(), NativeTerminalError> {
        let ptr = limit_lines
            .as_ref()
            .map(|val| val as *const usize as *const c_void)
            .unwrap_or(std::ptr::null());
        let result = unsafe {
            ghostty_terminal_set(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
                ptr,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_set(ScrollbackMaxLines)")
    }

    /// Update maximum scrollback size in bytes (None = unlimited).
    pub fn set_scrollback_limit_bytes(
        &mut self,
        limit_bytes: Option<usize>,
    ) -> Result<(), NativeTerminalError> {
        let ptr = limit_bytes
            .as_ref()
            .map(|val| val as *const usize as *const c_void)
            .unwrap_or(std::ptr::null());
        let result = unsafe {
            ghostty_terminal_set(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
                ptr,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_set(ScrollbackMaxBytes)")
    }

    /// Drops stored images, unplaced and oldest first, until each screen holds at most `bytes`.
    /// Text and the cursor stay where the images put them, and later images are still accepted
    /// up to the usual limit.
    pub fn trim_images(&mut self, bytes: usize) -> Result<(), NativeTerminalError> {
        for limit in [bytes as u64, super::png_decoder::IMAGE_LIMIT as u64] {
            // SAFETY: The live terminal copies this u64 option synchronously.
            let result = unsafe {
                ghostty_terminal_set(
                    self.handle.as_ptr(),
                    super::sys::kitty::STORAGE_LIMIT,
                    (&limit as *const u64).cast(),
                )
            };
            NativeTerminalError::from_c_result(result, "set(KittyImageStorageLimit)")?;
        }
        Ok(())
    }

    /// `None` means unlimited. A set limit can read back above the requested value: libghostty-vt
    /// never caps below one page of history.
    pub fn scrollback_limit_bytes(&self) -> Result<Option<usize>, NativeTerminalError> {
        super::queries::query_scrollback_max_bytes(self.handle)
    }

    /// Returns the OSC 8 hyperlink URI of the cell at viewport coordinates (col, row), if any.
    pub fn hyperlink_uri_at(
        &self,
        col: u16,
        row: u16,
    ) -> Result<Option<String>, NativeTerminalError> {
        selection::hyperlink_uri_at(self.handle, col, row)
    }

    /// VT bytes that rebuild this terminal's active screen and its scrollback in a fresh parser of
    /// the same size, aligned row for row so later output lands where it does here.
    pub fn reconstruction_bytes(&self) -> Result<Vec<u8>, NativeTerminalError> {
        super::vt_format::reconstruction_bytes(self.handle)
    }

    /// Frees the caches that exist only to render this terminal: the libghostty render state and
    /// row handles, and the decoded Kitty images. The terminal's pages, scrollback, selection and
    /// image storage are untouched; the next snapshot rebuilds both caches from them.
    pub fn release_render_caches(&mut self) {
        self.render_handles.get_mut().take();
        *self.image_cache.get_mut() = Default::default();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn holds_render_handles(&self) -> bool {
        self.render_handles.lock().is_some()
    }

    /// Plain text of one grid row in screen coordinates (scrollback first).
    pub fn screen_row_text(&self, row: usize) -> Result<String, NativeTerminalError> {
        let row = u32::try_from(row).map_err(|_| NativeTerminalError::LimitExceeded)?;
        selection::screen_row_text(self.handle, row)
    }

    /// Whether the terminal soft-wrapped one screen row (scrollback first) into the next.
    pub fn screen_row_wraps(&self, row: usize) -> Result<bool, NativeTerminalError> {
        let row = u32::try_from(row).map_err(|_| NativeTerminalError::LimitExceeded)?;
        selection::screen_row_wraps(self.handle, row)
    }

    /// Search through libghostty-vt's `ghostty_search`. Accepts only queries for which
    /// `ghostty_search_eligible` holds and then returns what `search_grid` returns.
    /// Evaluation path: the production search still goes through `search_grid`.
    pub fn search_with_ghostty(
        &mut self,
        query: &str,
        case_sensitive: bool,
    ) -> Result<Vec<(u16, u16, u16)>, NativeTerminalError> {
        search_with_ghostty(self.handle, query, case_sensitive)
    }
}

impl TerminalEngine for NativeTerminal {
    fn reset(&mut self) {
        // Release cached render state before resetting terminal pages.
        self.render_handles.get_mut().take();
        // SAFETY: Category: Foreign State Mutation.
        // Invariant: self.handle is verified non-null and valid terminal instance.
        unsafe {
            ghostty_terminal_reset(self.handle.as_ptr());
        }
        self.synchronized_output_deadline = None;
        self.animation_deadline.set(None);
        reset_selection_gesture(&self.gesture, self.handle);
    }

    fn dimensions(&self) -> Result<(u16, u16), NativeTerminalError> {
        let cols = self.cols()?;
        let rows = self.rows()?;
        Ok((cols, rows))
    }

    fn cols(&self) -> Result<u16, NativeTerminalError> {
        query_cols(self.handle)
    }

    fn rows(&self) -> Result<u16, NativeTerminalError> {
        query_rows(self.handle)
    }

    fn resize(
        &mut self,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<(), NativeTerminalError> {
        if cols == 0 || rows == 0 {
            return Err(NativeTerminalError::InvalidDimensions(cols, rows));
        }
        self.context.cols.store(cols, Ordering::Release);
        self.context.rows.store(rows, Ordering::Release);
        self.context
            .cell_width
            .store(cell_width_px, Ordering::Release);
        self.context
            .cell_height
            .store(cell_height_px, Ordering::Release);
        let synchronized_output = self.synchronized_output_enabled()?;

        // SAFETY: Category: Foreign State Mutation.
        // Invariant: self.handle is valid; non-zero dimensions; non-unwinding ABI.
        let result = unsafe {
            ghostty_terminal_resize(
                self.handle.as_ptr(),
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_resize")?;
        // Ghostty resize clears DEC 2026. Preserve the application's transaction and its
        // original deadline so repeated geometry changes cannot expose or prolong it.
        if synchronized_output {
            self.set_synchronized_output(true)?;
        }
        Ok(())
    }

    fn feed(&mut self, data: &[u8]) -> Result<(), NativeTerminalError> {
        if data.is_empty() {
            return Ok(());
        }

        // Anchor the newest primary-screen row so the rows this write drops from the top
        // can be counted: the anchor's screen row moves up by exactly that many.
        let prune_anchor = if query_is_alternate_screen(self.handle)? {
            None
        } else {
            Some(selection::bottom_screen_anchor(self.handle)?)
        };

        // SAFETY: Category: Buffer Borrowing across FFI.
        // Invariant: data.as_ptr() is valid for data.len() bytes; borrowed only synchronously.
        unsafe {
            ghostty_terminal_vt_write(self.handle.as_ptr(), data.as_ptr(), data.len());
        }
        if let Some((anchor, before_row)) = prune_anchor {
            if !query_is_alternate_screen(self.handle)? {
                let dropped = match selection::screen_anchor_row(self.handle, &anchor) {
                    Some(after_row) if after_row <= before_row => before_row - after_row,
                    // The anchored page left the screen (pruned, or replaced by a capacity
                    // adjustment). Over-counting is the safe direction: earlier coordinates
                    // become invalid rather than silently pointing at different text.
                    _ => before_row + 1,
                };
                self.scrollback_pruned_rows += u64::from(dropped);
            }
        }
        if self.synchronized_output_enabled()? {
            // A missing DEC 2026 reset must not freeze the terminal indefinitely.
            self.synchronized_output_deadline.get_or_insert_with(|| {
                tokio::time::Instant::now() + std::time::Duration::from_secs(1)
            });
        } else {
            self.synchronized_output_deadline = None;
        }
        Ok(())
    }

    fn set_title(&mut self, title: &str) -> Result<(), NativeTerminalError> {
        let g_str = GhosttyString {
            ptr: title.as_ptr(),
            len: title.len(),
        };

        // SAFETY: Category: Struct Layout and String Passing.
        // Invariant: &g_str matches GhosttyString { ptr, len }; bytes copied synchronously.
        let result = unsafe {
            ghostty_terminal_set(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_OPT_TITLE,
                &g_str as *const _ as *const c_void,
            )
        };

        NativeTerminalError::from_c_result(result, "ghostty_terminal_set(Title)")
    }

    fn title(&self) -> Result<String, NativeTerminalError> {
        query_title(self.handle)
    }

    fn take_title_changed(&mut self) -> bool {
        self.context.title_updated.swap(false, Ordering::AcqRel)
    }

    fn cursor_position(&self) -> Result<(u16, u16), NativeTerminalError> {
        query_cursor_position(self.handle)
    }

    fn cursor_state(&self) -> Result<CursorState, NativeTerminalError> {
        query_cursor_state(self.handle)
    }

    fn render_snapshot(&self) -> Result<RenderSnapshot, NativeTerminalError> {
        let mut snapshot = {
            let mut handles = self.render_handles.lock();
            capture_render_snapshot(self.handle.as_ptr(), &mut handles)?
        };
        // SAFETY: the handle keeps the terminal live, and this engine is its only user.
        let capture = unsafe {
            self.image_cache
                .borrow_mut()
                .capture(self.handle.as_ptr())?
        };
        let mut placeholder_tiles = super::placeholders::resolve_placements(
            &snapshot.grid,
            &capture.virtuals,
            self.context
                .cell_width
                .load(std::sync::atomic::Ordering::Acquire),
            self.context
                .cell_height
                .load(std::sync::atomic::Ordering::Acquire),
        );
        snapshot.images = capture.placements;
        snapshot.images.append(&mut placeholder_tiles);
        snapshot
            .images
            .sort_by_key(|placement| (placement.z, placement.image.id, placement.placement_id));
        Ok(snapshot)
    }

    fn encode_key(&self, event: &KeyEvent) -> Result<Vec<u8>, NativeTerminalError> {
        encode_key_event(self.handle.as_ptr(), event)
    }

    fn encode_key_with_option_as_alt(
        &self,
        event: &KeyEvent,
        option_as_alt: bool,
    ) -> Result<Vec<u8>, NativeTerminalError> {
        encode_key_event_with_option_as_alt(self.handle.as_ptr(), event, option_as_alt)
    }

    fn encode_mouse(&self, event: &MouseEvent) -> Result<Vec<u8>, NativeTerminalError> {
        encode_mouse_event(self.handle.as_ptr(), event)
    }

    fn scroll_viewport(&mut self, behavior: ScrollViewport) -> Result<(), NativeTerminalError> {
        scroll_viewport(self.handle, behavior);
        Ok(())
    }

    fn set_scrollback_limit_lines(
        &mut self,
        limit_lines: Option<usize>,
    ) -> Result<(), NativeTerminalError> {
        self.set_scrollback_limit_lines(limit_lines)
    }

    fn select_all(&mut self) -> Result<(), NativeTerminalError> {
        select_all(self.handle)
    }

    fn select_word_at(&mut self, col: u16, row: u16) -> Result<(), NativeTerminalError> {
        select_word_at(self.handle, col, row)
    }

    fn select_line_at(&mut self, row: u16) -> Result<(), NativeTerminalError> {
        select_line_at(self.handle, row)
    }

    fn select_range(
        &mut self,
        start: (u16, u32),
        end: (u16, u32),
        rectangle: bool,
    ) -> Result<(), NativeTerminalError> {
        selection::select_range(self.handle, start, end, rectangle)
    }

    fn scrollback_pruned_rows(&self) -> u64 {
        self.scrollback_pruned_rows
    }

    fn selection_text(&self) -> Result<Option<String>, NativeTerminalError> {
        selection_text(self.handle)
    }

    fn clear_selection(&mut self) -> Result<(), NativeTerminalError> {
        clear_selection(self.handle)
    }

    fn has_selection(&self) -> Result<bool, NativeTerminalError> {
        has_selection(self.handle)
    }

    fn selection_range(&self) -> Result<Option<(u16, u16, u16, u16)>, NativeTerminalError> {
        selection_range(self.handle)
    }

    fn bracketed_paste_enabled(&self) -> Result<bool, NativeTerminalError> {
        bracketed_paste_enabled(self.handle)
    }

    fn encode_paste(&self, text: &str) -> Result<Vec<u8>, NativeTerminalError> {
        encode_paste(self.handle, text)
    }

    fn encode_paste_with_bracketed_override(
        &self,
        text: &str,
        bracketed_override: Option<bool>,
    ) -> Result<Vec<u8>, NativeTerminalError> {
        encode_paste_with_override(self.handle, text, bracketed_override)
    }

    fn paste_is_safe(&self, text: &str) -> bool {
        paste_is_safe(text)
    }

    fn total_rows(&self) -> Result<usize, NativeTerminalError> {
        query_total_rows(self.handle)
    }

    fn scrollback_rows(&self) -> Result<usize, NativeTerminalError> {
        query_scrollback_rows(self.handle)
    }

    fn scrollbar(&self) -> Result<ScrollbarState, NativeTerminalError> {
        query_scrollbar(self.handle)
    }

    fn mouse_tracking_enabled(&self) -> Result<bool, NativeTerminalError> {
        query_mouse_tracking_enabled(self.handle)
    }

    fn is_alternate_screen(&self) -> Result<bool, NativeTerminalError> {
        query_is_alternate_screen(self.handle)
    }

    fn default_foreground(&self) -> Result<ColorRgb, NativeTerminalError> {
        query_default_foreground(self.handle)
    }

    fn default_background(&self) -> Result<ColorRgb, NativeTerminalError> {
        query_default_background(self.handle)
    }

    fn default_cursor_color(&self) -> Result<ColorRgb, NativeTerminalError> {
        query_default_cursor_color(self.handle)
    }

    fn palette(&self) -> Result<[ColorRgb; 256], NativeTerminalError> {
        query_palette(self.handle)
    }

    fn search_grid(
        &self,
        query: &str,
        case_sensitive: bool,
    ) -> Result<Vec<(u16, u16, u16)>, NativeTerminalError> {
        search_grid(
            self.handle,
            self.cols()?,
            self.total_rows()?,
            query,
            case_sensitive,
        )
    }

    fn line_text_at(&self, col: u16, row: u16) -> Result<String, NativeTerminalError> {
        line_text_at(self.handle, col, row)
    }

    fn line_wrap_at(&self, row: u16) -> Result<(bool, bool), NativeTerminalError> {
        line_wrap_at(self.handle, row)
    }

    fn bell_count(&self) -> u64 {
        self.context.bell_counter.load(Ordering::Relaxed)
    }

    fn take_bell_count(&mut self) -> u64 {
        self.context.bell_counter.swap(0, Ordering::Relaxed)
    }

    fn compression_activity(&self) -> Result<u64, NativeTerminalError> {
        let mut activity: u64 = 0;
        // SAFETY: The owned terminal is live and `activity` is a valid writable u64.
        let result =
            unsafe { ghostty_terminal_compression_activity(self.handle.as_ptr(), &mut activity) };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_compression_activity")?;
        Ok(activity)
    }

    fn compress_step(&mut self) -> Result<CompressionStep, NativeTerminalError> {
        let mut raw = GHOSTTY_TERMINAL_COMPRESSION_RESULT_UNSUPPORTED;
        // SAFETY: `&mut self` serializes this call with every other access to the live terminal,
        // as the header requires; `raw` is a valid writable result slot.
        let result = unsafe {
            ghostty_terminal_compress(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_COMPRESSION_MODE_INCREMENTAL,
                &mut raw,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_compress")?;
        match raw {
            GHOSTTY_TERMINAL_COMPRESSION_RESULT_UNSUPPORTED => Ok(CompressionStep::Unsupported),
            GHOSTTY_TERMINAL_COMPRESSION_RESULT_PENDING => Ok(CompressionStep::Pending),
            GHOSTTY_TERMINAL_COMPRESSION_RESULT_COMPLETE => Ok(CompressionStep::Complete),
            other => Err(NativeTerminalError::InvalidValue(format!(
                "ghostty_terminal_compress returned unknown result {other}"
            ))),
        }
    }

    fn memory_usage(&self) -> Result<MemoryUsage, NativeTerminalError> {
        let mut raw = GhosttyTerminalMemoryUsage::default();
        // SAFETY: The live terminal fills the sized struct whose `size` names this layout.
        let result = unsafe {
            ghostty_terminal_get(
                self.handle.as_ptr(),
                GHOSTTY_TERMINAL_DATA_MEMORY_USAGE,
                &mut raw as *mut GhosttyTerminalMemoryUsage as *mut c_void,
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_terminal_get(MemoryUsage)")?;
        Ok(MemoryUsage {
            compression_supported: raw.compression_supported,
            primary_pages: raw.primary_pages,
            primary_virtual_bytes: raw.primary_virtual_bytes,
            primary_resident_bytes: raw.primary_resident_bytes,
            primary_compressed_pages: raw.primary_compressed_pages,
            primary_compressed_bytes: raw.primary_compressed_bytes,
            primary_image_bytes: raw.primary_image_bytes,
            alternate_pages: raw.alternate_pages,
            alternate_virtual_bytes: raw.alternate_virtual_bytes,
            alternate_resident_bytes: raw.alternate_resident_bytes,
            alternate_compressed_pages: raw.alternate_compressed_pages,
            alternate_compressed_bytes: raw.alternate_compressed_bytes,
            alternate_image_bytes: raw.alternate_image_bytes,
        })
    }
}

fn local_machine_hostname() -> Option<&'static str> {
    static HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            #[cfg(unix)]
            {
                unsafe extern "C" {
                    fn gethostname(name: *mut std::ffi::c_char, len: usize) -> std::ffi::c_int;
                }
                let mut buf = [0u8; 256];
                // SAFETY: `buf` is a 256-byte writable buffer; we NUL-terminate defensively.
                if unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0 {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len() - 1);
                    if let Ok(name) = std::str::from_utf8(&buf[..end]) {
                        let trimmed = name.trim();
                        if !trimmed.is_empty() {
                            return Some(trimmed.to_owned());
                        }
                    }
                }
            }
            #[cfg(windows)]
            {
                if let Ok(name) = std::env::var("COMPUTERNAME") {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
            std::env::var("HOSTNAME")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .as_deref()
}

fn osc_pwd_host_is_local(host_part: &str, local_hostname: Option<&str>) -> bool {
    if host_part.is_empty() || host_part.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Some(local) = local_hostname.filter(|h| !h.is_empty()) else {
        return false;
    };
    if host_part.eq_ignore_ascii_case(local) {
        return true;
    }
    let host_short = host_part.split('.').next().unwrap_or("");
    let local_short = local.split('.').next().unwrap_or("");
    !host_short.is_empty() && host_short.eq_ignore_ascii_case(local_short)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::{clamp_animation_deadline, NativeTerminal};
    use crate::color::ColorRgb;
    use crate::compression::CompressionStep;
    use crate::engine::TerminalEngine;
    use crate::terminal::full_palette;
    use crate::{MouseAction, MouseButton, MouseEvent, MousePosition, MouseRendererSize};
    use ferryx_terminal_types::preferences::TerminalThemeColors;

    /// A looping two-frame 1x1 Kitty animation (red, then green), 100 ms per frame, image id 7.
    const KITTY_TWO_FRAME_ANIMATION: &[u8] = b"\x1b_Ga=T,f=32,s=1,v=1,i=7,q=2,C=1;/wAA/w==\x1b\\\
\x1b_Ga=f,f=32,s=1,v=1,i=7,z=100,q=2;AP8A/w==\x1b\\\
\x1b_Ga=a,i=7,r=1,z=100,q=2\x1b\\\
\x1b_Ga=a,i=7,s=3,q=2\x1b\\";

    #[test]
    fn kitty_animation_tick_advances_frames_and_stops() {
        let mut terminal = NativeTerminal::new(8, 6).unwrap();
        terminal.resize(8, 6, 8, 8).unwrap();
        terminal.feed(KITTY_TWO_FRAME_ANIMATION).unwrap();
        let image = |terminal: &NativeTerminal| {
            let snapshot = terminal.render_snapshot().unwrap();
            assert_eq!(
                snapshot.images.len(),
                1,
                "the animated image is placed once"
            );
            std::sync::Arc::clone(&snapshot.images[0].image)
        };

        assert!(
            terminal.animation_tick(0).unwrap().is_some(),
            "a looping animation reports when its next frame is due"
        );
        let first = image(&terminal);
        assert!(terminal.animation_tick(150).unwrap().is_some());
        let second = image(&terminal);
        assert_ne!(
            first.generation, second.generation,
            "a new animation frame must change the image generation the texture cache keys on"
        );
        assert_ne!(
            first.rgba, second.rgba,
            "the captured pixels follow the current frame"
        );

        terminal.feed(b"\x1b_Ga=a,i=7,s=1,q=2\x1b\\").unwrap();
        assert_eq!(
            terminal.animation_tick(300).unwrap(),
            None,
            "a stopped animation asks for no redraw"
        );
    }

    #[test]
    fn kitty_animation_deadline_is_never_sooner_than_one_frame_interval() {
        let epoch = std::time::Instant::now();
        let at = |ms: u64| {
            Some(tokio::time::Instant::from_std(
                epoch + std::time::Duration::from_millis(ms),
            ))
        };
        assert_eq!(clamp_animation_deadline(epoch, 100, 250), at(250));
        assert_eq!(clamp_animation_deadline(epoch, 100, 103), at(108));
        assert_eq!(clamp_animation_deadline(epoch, 100, 40), at(108));
    }

    #[test]
    fn kitty_animation_is_not_ticked_without_images() {
        let terminal = NativeTerminal::new(8, 6).unwrap();
        assert!(!terminal.advance_animations().unwrap());
        assert_eq!(terminal.animation_deadline(), None);
    }

    #[test]
    fn synchronized_output_survives_resize_until_redraw_completes() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        terminal.feed_str("\x1b[?2026h\x1b[2Jpartial").unwrap();
        let deadline = terminal.synchronized_output_deadline();

        terminal.resize(120, 30, 8, 16).unwrap();

        assert!(
            terminal.synchronized_output_enabled().unwrap(),
            "a geometry change must not publish a half-written synchronized frame"
        );
        assert_eq!(terminal.synchronized_output_deadline(), deadline);
        terminal.feed_str("\rcomplete\x1b[?2026l").unwrap();
        assert!(!terminal.synchronized_output_enabled().unwrap());
        assert_eq!(terminal.synchronized_output_deadline(), None);
    }

    #[test]
    fn synchronized_output_uses_vt_mode_and_a_bounded_deadline() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        terminal.feed_str("\x1b[?20").unwrap();
        assert!(!terminal.synchronized_output_enabled().unwrap());
        terminal.feed_str("26h").unwrap();
        let deadline = terminal.synchronized_output_deadline().unwrap();
        terminal.feed_str("more output").unwrap();
        assert_eq!(terminal.synchronized_output_deadline(), Some(deadline));
        assert!(!terminal
            .expire_synchronized_output(deadline - std::time::Duration::from_nanos(1))
            .unwrap());

        assert!(terminal.expire_synchronized_output(deadline).unwrap());

        assert!(!terminal.synchronized_output_enabled().unwrap());
        assert_eq!(terminal.synchronized_output_deadline(), None);
        terminal.feed_str("\x1b[?2026h").unwrap();
        terminal.reset();
        assert!(!terminal.synchronized_output_enabled().unwrap());
        assert_eq!(terminal.synchronized_output_deadline(), None);
    }

    #[test]
    fn test_full_palette_defaults_cube_grays_and_overrides() {
        let default_theme = TerminalThemeColors::default();
        let palette = full_palette(&default_theme);

        // Cube values
        assert_eq!(palette[16], ColorRgb::new(0, 0, 0)); // #000000
        assert_eq!(palette[17], ColorRgb::new(0, 0, 0x5f)); // #00005f
        assert_eq!(palette[57], ColorRgb::new(0x5f, 0, 0xff)); // #5f00ff
        assert_eq!(palette[231], ColorRgb::new(255, 255, 255)); // #ffffff

        // Gray ramp values
        assert_eq!(palette[232], ColorRgb::new(8, 8, 8)); // #080808
        assert_eq!(palette[255], ColorRgb::new(0xee, 0xee, 0xee)); // #eeeeee

        // Override wins
        let mut override_theme = TerminalThemeColors::default();
        override_theme
            .palette_overrides
            .push((200, "#123456".to_string()));
        let overridden_palette = full_palette(&override_theme);
        assert_eq!(overridden_palette[200], ColorRgb::new(0x12, 0x34, 0x56));
    }

    #[test]
    fn test_apply_theme_preferences_on_terminal() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        let mut theme = TerminalThemeColors {
            foreground: "#112233".to_string(),
            background: "#445566".to_string(),
            cursor: "#778899".to_string(),
            ..Default::default()
        };
        theme.palette_overrides.push((200, "#abcdef".to_string()));

        terminal
            .apply_theme_preferences(&theme)
            .expect("apply theme preferences");

        assert_eq!(
            terminal.default_foreground().expect("foreground"),
            ColorRgb::new(0x11, 0x22, 0x33)
        );
        assert_eq!(
            terminal.default_background().expect("background"),
            ColorRgb::new(0x44, 0x55, 0x66)
        );
        assert_eq!(
            terminal.default_cursor_color().expect("cursor"),
            ColorRgb::new(0x77, 0x88, 0x99)
        );
        let palette = terminal.palette().expect("palette");
        assert_eq!(palette[200], ColorRgb::new(0xab, 0xcd, 0xef));
    }

    #[test]
    fn off_viewport_cursor_suppresses_visibility() {
        let mut terminal = NativeTerminal::new(80, 5).expect("create terminal");
        for i in 0..20 {
            terminal
                .feed_str(&format!("line {}\r\n", i))
                .expect("feed lines");
        }
        let snapshot_bottom = terminal.render_snapshot().expect("snapshot bottom");
        assert!(
            snapshot_bottom.cursor.visible,
            "cursor at bottom should be visible"
        );

        terminal
            .scroll_viewport(crate::ScrollViewport::Top)
            .expect("scroll top");
        let snapshot_top = terminal.render_snapshot().expect("snapshot top");
        assert!(
            !snapshot_top.cursor.visible,
            "cursor outside visible viewport must have visible=false"
        );
        assert_eq!(snapshot_top.cursor.x, 0);
        assert_eq!(snapshot_top.cursor.y, 0);
    }

    #[test]
    fn native_terminal_ffi_probe_osc_2_reports_title_change_and_value() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        assert!(
            !terminal.take_title_changed(),
            "new terminal has no pending title event"
        );

        terminal
            .feed(b"\x1b]2;some-agent-title\x07")
            .expect("feed OSC 2 title through NativeTerminal::feed");

        let title_changed = terminal.take_title_changed();
        let title = terminal.title().expect("query title after OSC 2 callback");
        println!("title_changed={title_changed} title={title:?}");
        assert!(
            title_changed,
            "OSC 2 did not invoke the registered title callback"
        );
        assert_eq!(title, "some-agent-title");
        assert!(
            !terminal.take_title_changed(),
            "title event was not drained"
        );
    }

    #[test]
    fn native_terminal_ffi_probe_bel_reports_counter_observation() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        assert_eq!(
            terminal.take_bell_count(),
            0,
            "new terminal has no pending bells"
        );

        terminal
            .feed(&[0x07])
            .expect("feed BEL through NativeTerminal::feed");

        let bell_count = terminal.take_bell_count();
        println!("bell_count={bell_count}");
        assert_eq!(
            bell_count, 1,
            "BEL did not invoke the registered bell callback"
        );
        assert_eq!(
            terminal.take_bell_count(),
            0,
            "bell observation was not drained"
        );
    }

    #[test]
    fn native_terminal_alternate_screen_detection() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        assert!(
            !terminal
                .is_alternate_screen()
                .expect("query alternate screen"),
            "initial terminal must be primary screen"
        );

        // Enter alternate screen (\x1b[?1049h)
        terminal
            .feed(b"\x1b[?1049h")
            .expect("enter alternate screen");
        assert!(
            terminal
                .is_alternate_screen()
                .expect("query alternate screen"),
            "terminal must report alternate screen active after DECSET 1049"
        );

        // Exit alternate screen (\x1b[?1049l)
        terminal
            .feed(b"\x1b[?1049l")
            .expect("exit alternate screen");
        assert!(
            !terminal
                .is_alternate_screen()
                .expect("query alternate screen"),
            "terminal must report primary screen active after DECRST 1049"
        );
    }

    #[test]
    fn native_terminal_pointer_drag_installs_a_text_selection() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"select this terminal text")
            .expect("write selectable terminal text");
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y: 10.0 },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: None,
        };

        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 0.0))
            .expect("start selection drag");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Motion, 60.0))
            .expect("extend selection drag");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 60.0))
            .expect("finish selection drag");

        assert_eq!(
            terminal
                .selection_text()
                .expect("read selected terminal text"),
            Some("select".to_string()),
        );
    }

    #[test]
    fn native_terminal_double_click_selects_word_and_triple_click_selects_line() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"hello world ferryx\r\n")
            .expect("write selectable terminal text");
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, time_ns| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y: 10.0 },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: Some(time_ns),
        };

        // Click 1 on "world" (x = 75.0, col 7, 'o')
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 75.0, 1_000_000_000))
            .expect("first press");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 75.0, 1_050_000_000))
            .expect("first release");
        // Single click without drag should not select any text
        assert_eq!(
            terminal.selection_text().expect("query selection text"),
            None,
        );

        // Click 2 (double click) within 200ms at same location
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 75.0, 1_200_000_000))
            .expect("second press (double click)");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 75.0, 1_250_000_000))
            .expect("second release");
        assert_eq!(
            terminal.selection_text().expect("query word selection"),
            Some("world".to_string()),
        );

        // Click 3 (triple click) within 150ms at same location
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 75.0, 1_350_000_000))
            .expect("third press (triple click)");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 75.0, 1_400_000_000))
            .expect("third release");
        assert_eq!(
            terminal.selection_text().expect("query line selection"),
            Some("hello world ferryx".to_string()),
        );

        // Click 4 after interval expired (> 500ms, e.g. at 2.5s) resets to single click and clears selection
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 75.0, 2_500_000_000))
            .expect("single press after timeout");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 75.0, 2_550_000_000))
            .expect("single release after timeout");
        assert_eq!(
            terminal.selection_text().expect("query cleared selection"),
            None,
        );
    }

    #[test]
    fn native_terminal_double_click_drag_extends_selection_by_word() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"alpha beta gamma delta epsilon\r\n")
            .expect("write selectable terminal text");
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, time_ns: Option<u64>| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y: 10.0 },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: time_ns,
        };

        // Double click on "beta" (col 7, x = 75.0)
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 75.0, Some(1_000_000_000)))
            .expect("press 1");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 75.0, Some(1_050_000_000)))
            .expect("release 1");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 75.0, Some(1_200_000_000)))
            .expect("press 2 (double click)");
        assert_eq!(
            terminal.selection_text().expect("query word selection"),
            Some("beta".to_string()),
        );

        // Drag to "delta" (col 19, x = 195.0) - should extend selection to full words "beta gamma delta"
        terminal
            .handle_mouse_gesture(&event(MouseAction::Motion, 195.0, None))
            .expect("drag motion");
        assert_eq!(
            terminal
                .selection_text()
                .expect("query word drag selection"),
            Some("beta gamma delta".to_string()),
        );

        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 195.0, None))
            .expect("release drag");
        assert_eq!(
            terminal.selection_text().expect("query final selection"),
            Some("beta gamma delta".to_string()),
        );
    }

    #[test]
    fn native_terminal_double_click_selects_whole_url() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"open https://ferryx.dev/docs?tab=a#b now\r\n")
            .expect("write terminal line containing a URL");
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, time_ns| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y: 10.0 },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: Some(time_ns),
        };

        // "open " occupies cols 0..4, so the URL starts at col 5 and ends at col 35.
        // Double click anywhere inside the URL must select the entire URL.
        for (label, col) in [("scheme", 6u16), ("host", 16), ("path", 27), ("query", 33)] {
            let x = f32::from(col) * 10.0 + 5.0;
            let base = 1_000_000_000 + u64::from(col) * 10_000_000_000;
            terminal
                .handle_mouse_gesture(&event(MouseAction::Press, x, base))
                .expect("first press");
            terminal
                .handle_mouse_gesture(&event(MouseAction::Release, x, base + 50_000_000))
                .expect("first release");
            terminal
                .handle_mouse_gesture(&event(MouseAction::Press, x, base + 200_000_000))
                .expect("second press (double click)");
            terminal
                .handle_mouse_gesture(&event(MouseAction::Release, x, base + 250_000_000))
                .expect("second release");

            assert_eq!(
                terminal.selection_text().expect("query URL selection"),
                Some("https://ferryx.dev/docs?tab=a#b".to_string()),
                "double click on the {label} segment must select the whole URL",
            );
        }
    }

    #[test]
    fn native_terminal_double_click_outside_url_still_selects_word() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"open https://ferryx.dev/docs now\r\n")
            .expect("write terminal line containing a URL");
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, time_ns| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y: 10.0 },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: Some(time_ns),
        };

        // Column 1 sits inside the leading word "open", outside the URL span.
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 15.0, 1_000_000_000))
            .expect("first press");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 15.0, 1_050_000_000))
            .expect("first release");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 15.0, 1_200_000_000))
            .expect("second press (double click)");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 15.0, 1_250_000_000))
            .expect("second release");

        assert_eq!(
            terminal.selection_text().expect("query word selection"),
            Some("open".to_string()),
        );
    }

    #[test]
    fn native_terminal_double_click_stops_at_latin_hangul_boundary() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed("'us/f1-ui-matrix부' x\r\n".as_bytes())
            .expect("write mixed-script line");
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let double_click = |terminal: &mut NativeTerminal, x: f32, base_ns: u64| {
            let event = |action, time_ns| MouseEvent {
                action,
                button: (action == MouseAction::Press).then_some(MouseButton::Left),
                position: MousePosition { x, y: 10.0 },
                modifiers: Default::default(),
                size: Some(size),
                timestamp_ns: Some(time_ns),
            };
            for (action, time_ns) in [
                (MouseAction::Press, base_ns),
                (MouseAction::Release, base_ns + 50_000_000),
                (MouseAction::Press, base_ns + 200_000_000),
                (MouseAction::Release, base_ns + 250_000_000),
            ] {
                terminal
                    .handle_mouse_gesture(&event(action, time_ns))
                    .expect("double click gesture");
            }
            terminal.selection_text().expect("query word selection")
        };

        // Column 12 is inside "matrix"; column 16 is the wide Hangul cell.
        let latin = double_click(&mut terminal, 125.0, 1_000_000_000).expect("latin selection");
        assert!(latin.ends_with("matrix"), "got {latin:?}");
        assert!(!latin.contains('부'), "got {latin:?}");
        assert_eq!(
            double_click(&mut terminal, 165.0, 5_000_000_000),
            Some("부".to_string())
        );
    }

    /// Double click at column `press`, drag to column `drag` before releasing, and
    /// return the selected text.
    fn double_click_with_motion(line: &str, press: u16, drag: u16) -> Option<String> {
        double_click_with_motion_at_width(80, line, press, drag)
    }

    fn double_click_with_motion_at_width(
        cols: u16,
        line: &str,
        press: u16,
        drag: u16,
    ) -> Option<String> {
        double_clicked_terminal(cols, line, press, drag)
            .selection_text()
            .expect("query selection text")
    }

    fn double_clicked_terminal(cols: u16, line: &str, press: u16, drag: u16) -> NativeTerminal {
        let mut terminal = NativeTerminal::new(cols, 24).expect("create native terminal");
        terminal
            .feed(format!("{line}\r\n").as_bytes())
            .expect("write terminal line");
        let size = MouseRendererSize {
            screen_width: u32::from(cols) * 10,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let press_x = f32::from(press) * 10.0 + 5.0;
        let drag_x = f32::from(drag) * 10.0 + 6.0;
        for (action, x, time_ns) in [
            (MouseAction::Press, press_x, 1_000_000_000),
            (MouseAction::Release, press_x, 1_050_000_000),
            (MouseAction::Press, press_x, 1_200_000_000),
            (MouseAction::Motion, drag_x, 1_220_000_000),
            (MouseAction::Release, drag_x, 1_250_000_000),
        ] {
            terminal
                .handle_mouse_gesture(&MouseEvent {
                    action,
                    button: Some(MouseButton::Left),
                    position: MousePosition { x, y: 10.0 },
                    modifiers: Default::default(),
                    size: Some(size),
                    timestamp_ns: Some(time_ns),
                })
                .expect("double click gesture");
        }
        terminal
    }

    #[test]
    fn native_terminal_double_click_keeps_its_rules_through_pointer_motion() {
        // "보고서_최종.txt는": name in columns 0..=14, particle in 15..=16.
        for col in [0, 1, 6, 8, 11, 14] {
            assert_eq!(
                double_click_with_motion("보고서_최종.txt는 끝", col, col).as_deref(),
                Some("보고서_최종.txt"),
                "double click on column {col}"
            );
        }
        for (line, col, expected) in [
            ("보고서_최종.txt는 끝", 15, "는"),
            ("보고서_최종.txt 끝", 0, "보고서_최종.txt"),
            ("matrix부 x", 2, "matrix"),
            (
                "https://ferryx.dev/docs에서 x",
                10,
                "https://ferryx.dev/docs",
            ),
            ("https://ferryx.dev/docs에서 x", 23, "에서"),
        ] {
            assert_eq!(
                double_click_with_motion(line, col, col).as_deref(),
                Some(expected),
                "double click on column {col} of {line:?}"
            );
        }
    }

    #[test]
    fn native_terminal_double_click_selects_urls_containing_wide_glyphs() {
        // Columns 30 and 31 are the two cells of the glyph after "/wiki/".
        for url in [
            "https://ko.wikipedia.org/wiki/한국",
            "https://ko.wikipedia.org/wiki/분류:대한민국",
            "https://ja.wikipedia.org/wiki/サーバー",
        ] {
            for col in [10, 30, 31] {
                assert_eq!(
                    double_click_with_motion(&format!("{url} x"), col, col).as_deref(),
                    Some(url),
                    "double click on column {col}"
                );
            }
        }
        for (line, col, expected) in [
            (
                "http://localhost:3000/에서 확인",
                10,
                "http://localhost:3000/",
            ),
            ("https://a.com/x和https://b.com/y", 5, "https://a.com/x"),
            ("https://a.com/x和https://b.com/y", 20, "https://b.com/y"),
        ] {
            assert_eq!(
                double_click_with_motion(line, col, col).as_deref(),
                Some(expected),
                "double click on column {col} of {line:?}"
            );
        }
    }

    #[test]
    fn native_terminal_double_click_selects_a_wide_url_across_a_soft_wrap() {
        let url = "https://ko.wikipedia.org/wiki/한국";
        // At 31 columns the first wide glyph does not fit and leaves a blank last column;
        // at 32 the wrap falls between the two glyphs.
        for (cols, col) in [(31, 10), (31, 30), (32, 10), (32, 31)] {
            assert_eq!(
                double_click_with_motion_at_width(cols, &format!("{url} x"), col, col).as_deref(),
                Some(url),
                "double click on column {col} of {cols}"
            );
        }
        // The blank last column belongs to the particle that wrapped, not to the URL before it.
        assert_eq!(
            double_click_with_motion_at_width(24, "https://ferryx.dev/docs에서 x", 10, 10)
                .as_deref(),
            Some("https://ferryx.dev/docs")
        );
    }

    #[test]
    fn native_terminal_double_click_covers_both_cells_of_a_final_wide_glyph() {
        for (line, expected) in [
            ("https://ko.wikipedia.org/wiki/한국 x", (0, 0, 33, 0)),
            ("https://ferryx.dev/docs에서 x", (0, 0, 22, 0)),
        ] {
            let terminal = double_clicked_terminal(80, line, 10, 10);
            assert_eq!(
                terminal.selection_range().unwrap(),
                Some(expected),
                "{line:?}"
            );
        }
    }

    #[test]
    fn native_terminal_double_click_drag_applies_its_rules_to_both_ends() {
        let line = "보고서.txt는 https://ferryx.dev/docs에서";
        let expected = Some("보고서.txt는 https://ferryx.dev/docs");
        assert_eq!(double_click_with_motion(line, 2, 25).as_deref(), expected);
        assert_eq!(double_click_with_motion(line, 25, 2).as_deref(), expected);
    }

    #[test]
    fn native_terminal_double_click_selects_url_across_a_soft_wrap() {
        // 20 columns forces the URL to soft-wrap onto a second row.
        let mut terminal = NativeTerminal::new(20, 24).expect("create native terminal");
        terminal
            .feed(b"go https://ferryx.dev/docs/deep end\r\n")
            .expect("write soft-wrapped URL line");
        let size = MouseRendererSize {
            screen_width: 200,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, y, time_ns| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: Some(time_ns),
        };

        // Row 0 col 10 lands inside the URL host on the first visual row.
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 105.0, 10.0, 1_000_000_000))
            .expect("first press");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 105.0, 10.0, 1_050_000_000))
            .expect("first release");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 105.0, 10.0, 1_200_000_000))
            .expect("second press (double click)");
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 105.0, 10.0, 1_250_000_000))
            .expect("second release");

        assert_eq!(
            terminal.selection_text().expect("query URL selection"),
            Some("https://ferryx.dev/docs/deep".to_string()),
        );
    }

    #[test]
    fn test_selection_with_scrollback() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        for i in 0..50 {
            terminal.feed(format!("line {}\r\n", i).as_bytes()).unwrap();
        }
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, y, time_ns| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: Some(time_ns),
        };

        // Double click on row 10 in the visible viewport (which has line 37)
        let y = 10.0 * 20.0 + 10.0;
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 15.0, y, 1_000_000_000))
            .unwrap();
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 15.0, y, 1_050_000_000))
            .unwrap();
        terminal
            .handle_mouse_gesture(&event(MouseAction::Press, 15.0, y, 1_150_000_000))
            .unwrap();
        terminal
            .handle_mouse_gesture(&event(MouseAction::Release, 15.0, y, 1_200_000_000))
            .unwrap();

        assert_eq!(terminal.selection_text().unwrap(), Some("line".to_string()));
        // Viewport selection range must map to row 10 of the visible viewport
        assert_eq!(terminal.selection_range().unwrap(), Some((0, 10, 3, 10)));

        // Scroll to top: line 37 is now below the viewport, so viewport selection range is None
        terminal
            .scroll_viewport(crate::ScrollViewport::Top)
            .unwrap();
        assert_eq!(terminal.selection_range().unwrap(), None);
        // But the active selection text remains retained
        assert_eq!(terminal.selection_text().unwrap(), Some("line".to_string()));

        // Scroll back to bottom: line 37 is visible at row 10 again
        terminal
            .scroll_viewport(crate::ScrollViewport::Bottom)
            .unwrap();
        assert_eq!(terminal.selection_range().unwrap(), Some((0, 10, 3, 10)));
    }

    /// The user's selection must survive a heavy output burst. Streaming thousands of lines
    /// through a pane must never silently clear or rewrite the retained selection; that
    /// behaviour (aggressive redraw discarding selections) is exactly why power users reject
    /// other multiplexers, so it is pinned here as a regression test.
    /// Heavy output burst: thousands of lines arrive while the selection is active.
    /// The retained selection text is unchanged by the burst.
    #[test]
    fn selection_survives_a_heavy_output_burst() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        for i in 0..200 {
            terminal
                .feed(format!("prelude line {}\r\n", i).as_bytes())
                .unwrap();
        }
        // Same viewport geometry and gesture shape as the drag-selection test above.
        let size = MouseRendererSize {
            screen_width: 800,
            screen_height: 480,
            cell_width: 10,
            cell_height: 20,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        };
        let event = |action, x, y, time_ns| MouseEvent {
            action,
            button: (action == MouseAction::Press).then_some(MouseButton::Left),
            position: MousePosition { x, y },
            modifiers: Default::default(),
            size: Some(size),
            timestamp_ns: Some(time_ns),
        };

        // Drag from column 0 to column 12 on viewport row 10 to install a selection.
        terminal
            .handle_mouse_gesture(&event(
                MouseAction::Press,
                0.0,
                10.0 * 20.0 + 10.0,
                1_000_000_000,
            ))
            .unwrap();
        terminal
            .handle_mouse_gesture(&event(
                MouseAction::Motion,
                12.0 * 10.0,
                10.0 * 20.0 + 10.0,
                1_050_000_000,
            ))
            .unwrap();
        terminal
            .handle_mouse_gesture(&event(
                MouseAction::Release,
                12.0 * 10.0,
                10.0 * 20.0 + 10.0,
                1_060_000_000,
            ))
            .unwrap();

        let before = terminal.selection_text().expect("query selection text");
        assert!(
            before.is_some(),
            "the drag gesture must install a selection before the burst"
        );

        // Heavy output burst: thousands of lines arrive while the selection is active.
        for i in 0..5_000 {
            terminal
                .feed(format!("burst line {}\r\n", i).as_bytes())
                .unwrap();
        }

        assert_eq!(
            terminal.selection_text().unwrap(),
            before,
            "a heavy output burst must not alter the retained selection",
        );

        // Clearing must still be possible and observable once the user asks for it.
        terminal.clear_selection().unwrap();
        assert_eq!(terminal.selection_text().unwrap(), None);
    }

    #[test]
    fn test_line_text_at_reads_unwrapped_line_without_modifying_selection() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"Visit https://ferryx.dev/docs for information\r\n")
            .unwrap();
        terminal
            .feed(b"ERROR at src/components/App.tsx:42:10 in test\r\n")
            .unwrap();

        // Row 0 has the URL
        let line0 = terminal.line_text_at(10, 0).expect("read line 0");
        assert!(line0.contains("https://ferryx.dev/docs"));

        // Row 1 has the file path
        let line1 = terminal.line_text_at(15, 1).expect("read line 1");
        assert!(line1.contains("src/components/App.tsx:42:10"));

        // Active selection should remain None (not altered by reading line text)
        assert_eq!(terminal.selection_text().unwrap(), None);
    }

    #[test]
    fn test_line_wrap_at_reports_soft_wrap_but_not_explicit_newline() {
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        // Row 0 is exactly full and ends with an explicit newline; rows 1-2 are one
        // logical line the terminal wrapped itself.
        terminal
            .feed(b"0123456789\r\nabcdefghijKLM")
            .expect("feed full row and wrapped line");

        assert_eq!(terminal.line_wrap_at(0).unwrap(), (false, false));
        assert_eq!(terminal.line_wrap_at(1).unwrap(), (true, false));
        assert_eq!(terminal.line_wrap_at(2).unwrap(), (false, true));
    }

    #[test]
    fn test_line_text_at_preserves_leading_whitespace_for_indented_lines() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"        alpha/one.ts:1:1 and beta/two.ts:2:2\r\n")
            .unwrap();

        let line = terminal.line_text_at(8, 0).expect("read indented line");
        assert!(line.starts_with("        alpha/one.ts:1:1"));
        assert_eq!(&line[8..24], "alpha/one.ts:1:1");
    }

    #[test]
    fn test_line_text_at_returns_physical_wrapped_rows_with_full_width() {
        let mut terminal = NativeTerminal::new(20, 5).expect("create native terminal");
        let before = "keep selection";
        terminal
            .feed(format!("{before}\r\n").as_bytes())
            .expect("feed prior selection text");
        terminal
            .select_word_at(1, 0)
            .expect("select a known word before wrapped output");

        terminal
            .feed(b"abcdefghijklmnopqrsZ0123456789")
            .expect("feed wrapped path and final-column marker");
        let selection_before = terminal.selection_text().expect("read selection before");

        let first = terminal
            .line_text_at(4, 1)
            .expect("read first physical row");
        let second = terminal
            .line_text_at(4, 2)
            .expect("read second physical row");

        assert_eq!(first, "abcdefghijklmnopqrsZ");
        assert_eq!(first.chars().nth(19), Some('Z'));
        assert_eq!(second.trim_end(), "0123456789");
        assert_eq!(
            terminal.selection_text().expect("read selection after"),
            selection_before,
            "reading physical rows must not modify the active selection"
        );
    }

    #[test]
    fn test_line_text_at_uses_scrolled_viewport_row() {
        let mut terminal = NativeTerminal::new(20, 2).expect("create native terminal");
        terminal
            .feed(b"history row marker\r\n")
            .expect("feed oldest history row");
        for line in ["middle row", "bottom row", "live row", "newest row"] {
            terminal
                .feed(format!("{line}\r\n").as_bytes())
                .expect("feed terminal history");
        }

        terminal
            .scroll_viewport(crate::ScrollViewport::Top)
            .expect("scroll viewport to top");

        let row = terminal.line_text_at(0, 0).expect("read top viewport row");
        assert_eq!(row.trim_end(), "history row marker");
    }

    #[test]
    fn top_anchored_scroll_region_creates_scrollback() {
        // Reference parity: xterm's BufferService.scroll creates history whenever
        // scrollTop === 0, whatever the bottom margin. A bottom-anchored TUI that
        // pins a status bar with ESC[1;Nr must still keep every row that scrolls off
        // the top of the region; gating this on a full-screen bottom margin made the
        // history drop most of a live agent session.
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        // Region rows 1..=4 (1-based) => 0-indexed top=0, bottom=3 on a 5-row screen.
        terminal.feed_str("\x1b[1;4r").expect("set scroll region");
        for i in 0..8 {
            terminal
                .feed(format!("L{}\r\n", i).as_bytes())
                .expect("feed output");
        }
        assert!(
            terminal.scrollback_rows().expect("query scrollback") > 0,
            "a region anchored at row 0 must retain scrollback like the reference emulator"
        );
    }

    #[test]
    fn region_whose_top_is_below_row_zero_never_creates_scrollback() {
        // The complement of the reference rule: with the region's top below row 0
        // the scroll is strictly in place, so nothing reaches history.
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        // Region rows 2..=4 (1-based) => 0-indexed top=1, bottom=3.
        terminal.feed_str("\x1b[2;4r").expect("set scroll region");
        for i in 0..8 {
            terminal
                .feed(format!("L{}\r\n", i).as_bytes())
                .expect("feed output");
        }
        assert_eq!(
            terminal.scrollback_rows().expect("query scrollback"),
            0,
            "a region whose top is not row 0 scrolls in place and must not create history"
        );
    }

    #[test]
    fn full_screen_region_still_creates_scrollback() {
        // Control: the default full-screen region keeps the standard
        // scroll-on-linefeed history behavior unchanged by the partial-region
        // fix.
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        for i in 0..8 {
            terminal
                .feed(format!("L{}\r\n", i).as_bytes())
                .expect("feed output");
        }
        assert!(
            terminal.scrollback_rows().expect("query scrollback") > 0,
            "full-screen scrolling must retain scrollback history"
        );
    }

    #[test]
    fn native_terminal_hyperlink_uri_at() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal
            .feed(b"\x1b]8;;file:///tmp/a.txt\x1b\\LINK\x1b]8;;\x1b\\ plain")
            .expect("feed OSC 8 hyperlink");
        assert_eq!(
            terminal.hyperlink_uri_at(1, 0).unwrap().as_deref(),
            Some("file:///tmp/a.txt")
        );
        assert_eq!(terminal.hyperlink_uri_at(5, 0).unwrap(), None);
    }

    #[test]
    fn select_range_selects_across_wrapped_rows() {
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        terminal.feed(b"abcdefghijklmnopqrstuvwxy").unwrap();

        // (2,0) is 'c'; (4,2) is 'y' after two soft wraps. Endpoint order must not matter.
        terminal.select_range((4, 2), (2, 0), false).unwrap();

        assert_eq!(
            terminal.selection_text().unwrap(),
            Some("cdefghijklmnopqrstuvwxy".to_string())
        );
    }

    #[test]
    fn select_range_rectangle_selects_a_block() {
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        terminal.feed(b"abcdef\r\nghijkl\r\nmnopqr").unwrap();

        terminal.select_range((1, 0), (3, 2), true).unwrap();

        assert_eq!(
            terminal.selection_text().unwrap(),
            Some("bcd\nhij\nnop".to_string())
        );
    }

    #[test]
    fn select_range_reaches_into_scrollback() {
        let mut terminal = NativeTerminal::new(20, 5).expect("create native terminal");
        for i in 0..20 {
            terminal
                .feed(format!("line {i:02}\r\n").as_bytes())
                .unwrap();
        }
        assert!(terminal.scrollback_rows().unwrap() > 1);
        assert!(
            terminal.scrollbar().unwrap().offset > 1,
            "row 1 must be above the viewport"
        );

        terminal.select_range((0, 1), (6, 1), false).unwrap();

        assert_eq!(
            terminal.selection_text().unwrap(),
            Some("line 01".to_string())
        );
    }

    #[test]
    fn select_range_survives_scrollback_pruning() {
        let mut terminal = NativeTerminal::new(20, 5).expect("create native terminal");
        // Pruning is page-granular, so keep the limit well above one page; otherwise a
        // single prune discards everything, including the line under test.
        terminal.set_scrollback_limit_lines(Some(10_000)).unwrap();
        let mut next = 0u64;
        let mut emit = |terminal: &mut NativeTerminal, count: u64| {
            for _ in 0..count {
                terminal
                    .feed(format!("row {next:06}\r\n").as_bytes())
                    .unwrap();
                next += 1;
            }
        };

        // Fill scrollback past its limit so further lines prune from the top.
        emit(&mut terminal, 40_000);
        let pruned_before = terminal.scrollback_pruned_rows();
        assert!(pruned_before > 0, "scrollback must be full and pruning");
        // Every emitted line plus the trailing empty cursor row is either retained or pruned.
        assert_eq!(
            pruned_before + terminal.total_rows().unwrap() as u64,
            40_001
        );

        // Line i was born at screen row i, so it now sits at i - pruned.
        let target_line = 39_990u64;
        let row = u32::try_from(target_line - pruned_before).unwrap();
        terminal.select_range((0, row), (9, row), false).unwrap();
        let expected = Some(format!("row {target_line:06}"));
        assert_eq!(terminal.selection_text().unwrap(), expected);

        // Emit lines until at least one more page is pruned.
        let mut extra = 0u64;
        while terminal.scrollback_pruned_rows() == pruned_before {
            emit(&mut terminal, 1);
            extra += 1;
            assert!(extra < 20_000, "pruning never advanced");
        }
        let delta = terminal.scrollback_pruned_rows() - pruned_before;
        assert_eq!(
            terminal.scrollback_pruned_rows() + terminal.total_rows().unwrap() as u64,
            40_001 + extra,
            "the pruned count must equal the rows that left the screen"
        );
        assert!(u64::from(row) >= delta, "target line was itself pruned");

        let shifted = row - u32::try_from(delta).unwrap();
        terminal
            .select_range((0, shifted), (9, shifted), false)
            .unwrap();
        assert_eq!(terminal.selection_text().unwrap(), expected);
    }

    /// Writes `lines` numbered rows and drains incremental compression, returning the final step.
    fn fill_and_compress(terminal: &mut NativeTerminal, lines: usize) -> CompressionStep {
        terminal.set_scrollback_limit_lines(Some(50_000)).unwrap();
        let mut input = String::with_capacity(lines * 48);
        for i in 0..lines {
            input.push_str(&format!(
                "line {i:06} repeated and compressible terminal history\r\n"
            ));
        }
        terminal.feed_str(&input).unwrap();
        // Each step inspects a bounded number of pages, so a pass over 20,000 rows ends well
        // inside this bound; reaching it means the pass never completes.
        for _ in 0..100_000 {
            match terminal.compress_step().unwrap() {
                CompressionStep::Pending => continue,
                done => return done,
            }
        }
        panic!("incremental compression never completed");
    }

    #[test]
    fn compress_step_compresses_idle_scrollback_where_supported() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        let fresh = terminal.memory_usage().unwrap();
        assert_eq!(fresh.primary_compressed_pages, 0);
        let activity_before = terminal.compression_activity().unwrap();

        let step = fill_and_compress(&mut terminal, 20_000);
        assert_ne!(
            terminal.compression_activity().unwrap(),
            activity_before,
            "writing scrollback must change the compression activity token"
        );

        let usage = terminal.memory_usage().unwrap();
        assert!(usage.primary_pages > fresh.primary_pages);
        assert!(usage.primary_resident_bytes > 0);
        if usage.compression_supported {
            assert_eq!(step, CompressionStep::Complete);
            assert!(usage.primary_compressed_pages > 0, "{usage:?}");
            assert!(usage.primary_compressed_bytes > 0, "{usage:?}");
            assert!(
                usage.primary_resident_bytes <= usage.primary_virtual_bytes,
                "{usage:?}"
            );
        } else {
            assert_eq!(step, CompressionStep::Unsupported);
            assert_eq!(usage.primary_compressed_pages, 0);
            assert_eq!(usage.primary_compressed_bytes, 0);
        }
    }

    #[test]
    fn search_grid_reads_through_compressed_scrollback() {
        let mut terminal = NativeTerminal::new(80, 24).unwrap();
        fill_and_compress(&mut terminal, 20_000);

        // Line 0 lives on the oldest page, the first one compressed.
        assert_eq!(
            terminal.search_grid("line 000000 ", true).unwrap(),
            vec![(0, 0, 11)]
        );
        assert_eq!(
            terminal.screen_row_text(1).unwrap().trim_end(),
            "line 000001 repeated and compressible terminal history"
        );
        assert_eq!(terminal.search_grid("line 019999 ", true).unwrap().len(), 1);
    }

    type GridMatches = Vec<(u16, u16, u16)>;

    #[test]
    fn search_grid_matches_wide_glyphs_and_covers_both_of_their_cells() {
        let mut terminal = NativeTerminal::new(40, 5).unwrap();
        // 한국 in columns 0..=3, "ab" in 5..=6, 대한민국 in 7..=14, "c" in 16.
        terminal.feed_str("한국 ab대한민국 c").unwrap();
        let cases: [(&str, GridMatches); 9] = [
            ("한", vec![(0, 0, 1), (0, 9, 10)]),
            ("한국", vec![(0, 0, 3)]),
            ("한민국", vec![(0, 9, 14)]),
            ("대한민국", vec![(0, 7, 14)]),
            ("B대", vec![(0, 6, 8)]),
            ("국 ab대", vec![(0, 2, 8)]),
            ("국 c", vec![(0, 13, 16)]),
            ("ab", vec![(0, 5, 6)]),
            ("한 국", vec![]),
        ];
        for (query, expected) in cases {
            assert_eq!(
                terminal.search_grid(query, false).unwrap(),
                expected,
                "{query:?}"
            );
        }
        assert_eq!(
            terminal.search_grid("b대한민국", true).unwrap(),
            vec![(0, 6, 14)]
        );
    }

    #[test]
    fn search_grid_follows_soft_wraps() {
        // At 5 columns 한 does not fit after "abcd", nor 대 after 한국: each leaves a spacer
        // head in column 4.
        let cases: [(u16, &str, &str, GridMatches); 10] = [
            (5, "abcd한국대", "한국", vec![(1, 0, 3)]),
            (5, "abcd한국대", "d한", vec![(0, 3, 3)]),
            (5, "abcd한국대", "abcd한국", vec![(0, 0, 3)]),
            (5, "abcd한국대", "국대", vec![(1, 2, 3)]),
            (5, "abcd한국대", "d한국대", vec![(0, 3, 3)]),
            (5, "abcd한국대", "d 한", vec![]),
            (4, "가나다라", "나다", vec![(0, 2, 3)]),
            (4, "가나\r\n다라", "나다", vec![]),
            (4, "abcdefab", "ab", vec![(0, 0, 1), (1, 2, 3)]),
            (4, "abcdefab", "cdefa", vec![(0, 2, 3)]),
        ];
        for (cols, text, query, expected) in cases {
            for case_sensitive in [true, false] {
                let mut terminal = NativeTerminal::new(cols, 5).unwrap();
                terminal.feed_str(text).unwrap();
                assert_eq!(
                    terminal.search_grid(query, case_sensitive).unwrap(),
                    expected,
                    "{query:?} in {text:?} at {cols} columns"
                );
            }
        }
    }

    #[test]
    fn search_with_ghostty_reports_wrapped_matches_like_search_grid() {
        let mut terminal = NativeTerminal::new(4, 5).unwrap();
        terminal.feed_str("abcdefab").unwrap();
        for (query, expected) in [
            ("abcdefab", (0, 0, 3)),
            ("cdefa", (0, 2, 3)),
            ("de", (0, 3, 3)),
            ("ef", (1, 0, 1)),
        ] {
            assert_eq!(
                terminal.search_with_ghostty(query, false).unwrap(),
                vec![expected],
                "{query:?}"
            );
            assert_eq!(
                terminal.search_grid(query, false).unwrap(),
                vec![expected],
                "{query:?}"
            );
        }
    }

    #[test]
    fn select_range_rejects_out_of_bounds_cells() {
        let mut terminal = NativeTerminal::new(10, 5).expect("create native terminal");
        let total = terminal.total_rows().unwrap() as u32;

        for (start, end) in [
            ((10, 0), (0, 0)),
            ((0, 0), (0, total)),
            ((0, u32::MAX), (0, 0)),
        ] {
            assert!(
                matches!(
                    terminal.select_range(start, end, false),
                    Err(crate::NativeTerminalError::InvalidValue(_))
                ),
                "{start:?}..{end:?} must be a typed error"
            );
        }
        assert_eq!(terminal.selection_text().unwrap(), None);
    }

    #[test]
    fn render_snapshot_reuses_cached_handles_across_updates_and_resets_cleanly() {
        // Captures through the cached handles share the rows Ghostty reports clean; each one must
        // equal a full capture from a fresh render state.
        fn assert_matches_full_capture(
            terminal: &NativeTerminal,
            snap: &crate::snapshot::RenderSnapshot,
        ) {
            let full = super::capture_render_snapshot(terminal.handle.as_ptr(), &mut None)
                .expect("full capture");
            assert_eq!(
                (snap.cols, snap.rows, &snap.cursor, &snap.grid),
                (full.cols, full.rows, &full.cursor, &full.grid)
            );
        }
        fn cached_row(
            terminal: &NativeTerminal,
            row: usize,
        ) -> std::sync::Arc<Vec<crate::snapshot::CellSnapshot>> {
            let guard = terminal.render_handles.lock();
            std::sync::Arc::clone(&guard.as_ref().expect("cached handles").grid[row])
        }

        let mut terminal = NativeTerminal::new(20, 4).expect("create native terminal");
        assert!(terminal.render_handles.lock().is_none());

        terminal.feed_str("hello").unwrap();
        let snap1 = terminal.render_snapshot().unwrap();
        assert_eq!(snap1.row_text(0).trim_end(), "hello");
        assert_matches_full_capture(&terminal, &snap1);
        let untouched_row = cached_row(&terminal, 3);

        let ptrs_after_first = {
            let guard = terminal.render_handles.lock();
            let h = guard
                .as_ref()
                .expect("handles must be cached after first snapshot");
            (
                h.render_state.0.as_ptr() as usize,
                h.row_iterator.0.as_ptr() as usize,
                h.row_cells.0.as_ptr() as usize,
            )
        };

        // Mutate text, resize, switch to alt screen and back — handles stay cached and reused.
        terminal.feed_str(" world").unwrap();
        let snap2 = terminal.render_snapshot().unwrap();
        assert_eq!(snap2.row_text(0).trim_end(), "hello world");
        assert_matches_full_capture(&terminal, &snap2);
        assert!(
            std::sync::Arc::ptr_eq(&cached_row(&terminal, 3), &untouched_row),
            "a row the edit did not touch is shared from the previous capture"
        );

        terminal.resize(30, 6, 8, 16).unwrap();
        let snap3 = terminal.render_snapshot().unwrap();
        assert_eq!((snap3.cols, snap3.rows), (30, 6));
        assert_eq!(snap3.row_text(0).trim_end(), "hello world");
        assert_matches_full_capture(&terminal, &snap3);

        terminal.feed(b"\x1b[?1049h\x1b[HALT").unwrap();
        let snap_alt = terminal.render_snapshot().unwrap();
        assert_eq!(snap_alt.row_text(0).trim_end(), "ALT");
        assert_matches_full_capture(&terminal, &snap_alt);

        terminal.feed(b"\x1b[?1049l").unwrap();
        let snap_back = terminal.render_snapshot().unwrap();
        assert_eq!(snap_back.row_text(0).trim_end(), "hello world");
        assert_matches_full_capture(&terminal, &snap_back);

        for line in 0..12 {
            terminal.feed_str(&format!("\r\nscroll {line}")).unwrap();
        }
        assert_matches_full_capture(&terminal, &terminal.render_snapshot().unwrap());
        terminal
            .scroll_viewport(crate::ScrollViewport::Top)
            .unwrap();
        let snap_top = terminal.render_snapshot().unwrap();
        assert_eq!(snap_top.row_text(0).trim_end(), "hello world");
        assert_matches_full_capture(&terminal, &snap_top);
        terminal
            .scroll_viewport(crate::ScrollViewport::Bottom)
            .unwrap();
        let snap_bottom = terminal.render_snapshot().unwrap();
        assert_eq!(snap_bottom.row_text(5).trim_end(), "scroll 11");
        assert_matches_full_capture(&terminal, &snap_bottom);

        let ptrs_after_reuse = {
            let guard = terminal.render_handles.lock();
            let h = guard.as_ref().expect("handles must remain cached");
            (
                h.render_state.0.as_ptr() as usize,
                h.row_iterator.0.as_ptr() as usize,
                h.row_cells.0.as_ptr() as usize,
            )
        };
        assert_eq!(
            ptrs_after_first, ptrs_after_reuse,
            "render_state, row_iterator, and row_cells handles must be reused across frames"
        );

        // Reset clears cached handles; subsequent snapshot cleanly re-allocates and reads blank screen.
        terminal.reset();
        assert!(terminal.render_handles.lock().is_none());
        let snap_after_reset = terminal.render_snapshot().unwrap();
        assert_eq!(snap_after_reset.row_text(0).trim_end(), "");
        assert!(terminal.render_handles.lock().is_some());
        assert_matches_full_capture(&terminal, &snap_after_reset);
        terminal.feed_str("after reset").unwrap();
        assert_matches_full_capture(&terminal, &terminal.render_snapshot().unwrap());
    }

    /// Base64 of the clipboard payload `Hello`, and the decoded text itself.
    const CLIPBOARD_PAYLOAD_B64: &[u8] = b"SGVsbG8=";
    const CLIPBOARD_PAYLOAD_TEXT: &[u8] = b"Hello";

    fn feed_one_byte_at_a_time(terminal: &mut NativeTerminal, bytes: &[u8]) {
        for byte in bytes {
            terminal
                .feed(std::slice::from_ref(byte))
                .expect("feed one byte");
        }
    }

    fn pty_reply_bytes(terminal: &NativeTerminal) -> Vec<u8> {
        terminal
            .buffered_pty_writes()
            .into_iter()
            .flat_map(|record| record.data)
            .collect()
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    /// No clipboard contents and no successful clipboard reply reached the PTY.
    fn assert_no_clipboard_reply(terminal: &NativeTerminal, case: &str) {
        let replies = pty_reply_bytes(terminal);
        for forbidden in [
            CLIPBOARD_PAYLOAD_B64,
            CLIPBOARD_PAYLOAD_TEXT,
            b"\x1b]52;".as_slice(),
            b"\x1b]1337;".as_slice(),
            b"status=DONE".as_slice(),
            b"status=OK".as_slice(),
        ] {
            assert!(
                !contains(&replies, forbidden),
                "{case}: PTY reply carries clipboard bytes {:?}: {:?}",
                String::from_utf8_lossy(forbidden),
                String::from_utf8_lossy(&replies)
            );
        }
    }

    #[test]
    fn osc_52_clipboard_reads_are_ignored_for_bel_and_st_terminators() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        terminal.feed(b"\x1b]52;c;?\x07").expect("feed BEL read");
        terminal.feed(b"\x1b]52;c;?\x1b\\").expect("feed ST read");
        feed_one_byte_at_a_time(&mut terminal, b"\x1b]52;p;?\x1b\\");

        assert!(
            pty_reply_bytes(&terminal).is_empty(),
            "an OSC 52 read must get no reply at all: {:?}",
            String::from_utf8_lossy(&pty_reply_bytes(&terminal))
        );
        assert_eq!(terminal.context.clipboard_write_denied_count(), 0);
        assert_eq!(
            terminal.take_bell_count(),
            0,
            "BEL terminating an OSC is not a bell"
        );
    }

    #[test]
    fn osc_52_clipboard_writes_reach_the_deny_callback_and_never_the_pty() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        let mut write = b"\x1b]52;c;".to_vec();
        write.extend_from_slice(CLIPBOARD_PAYLOAD_B64);
        write.push(0x07);

        terminal.feed(&write).expect("feed OSC 52 write");
        assert_eq!(
            terminal.context.clipboard_write_denied_count(),
            1,
            "the OSC 52 write did not reach the deny callback"
        );

        // The same write delivered one byte per feed call, across the ESC boundary.
        feed_one_byte_at_a_time(&mut terminal, &write);
        assert_eq!(
            terminal.context.clipboard_write_denied_count(),
            2,
            "a chunk-split OSC 52 write did not reach the deny callback"
        );

        // An empty payload asks to clear the clipboard; it is denied the same way if it is
        // delivered at all, and never answered.
        terminal.feed(b"\x1b]52;c;\x07").expect("feed OSC 52 clear");
        assert!(terminal.context.clipboard_write_denied_count() >= 2);

        assert!(
            pty_reply_bytes(&terminal).is_empty(),
            "OSC 52 has no write acknowledgement, so nothing may reach the PTY: {:?}",
            String::from_utf8_lossy(&pty_reply_bytes(&terminal))
        );
        let screen = terminal.render_snapshot().expect("snapshot");
        assert!(
            (0..screen.rows as usize).all(|row| !screen.row_text(row).contains("SGVsbG8")),
            "clipboard payload leaked onto the screen"
        );
    }

    #[test]
    fn osc_1337_copy_to_clipboard_is_denied() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        let mut copy = b"\x1b]1337;Copy=:".to_vec();
        copy.extend_from_slice(CLIPBOARD_PAYLOAD_B64);
        copy.push(0x07);
        let mut copy_to_clipboard = b"\x1b]1337;CopyToClipboard=\x07".to_vec();
        copy_to_clipboard.extend_from_slice(b"\x1b]1337;EndCopy\x1b\\");

        terminal.feed(&copy).expect("feed OSC 1337 Copy");
        terminal
            .feed(&copy_to_clipboard)
            .expect("feed OSC 1337 CopyToClipboard");
        feed_one_byte_at_a_time(&mut terminal, &copy);

        assert_no_clipboard_reply(&terminal, "OSC 1337");
        assert!(
            pty_reply_bytes(&terminal).is_empty(),
            "OSC 1337 has no write acknowledgement, so nothing may reach the PTY"
        );
    }

    #[test]
    fn kitty_osc_5522_clipboard_reads_and_writes_are_refused() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        let read = b"\x1b]5522;type=read;dGV4dC9wbGFpbg==\x1b\\".as_slice();
        let mut write = b"\x1b]5522;type=write\x1b\\".to_vec();
        write.extend_from_slice(b"\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;");
        write.extend_from_slice(CLIPBOARD_PAYLOAD_B64);
        write.extend_from_slice(b"\x1b\\\x1b]5522;type=wdata\x1b\\");

        terminal.feed(read).expect("feed OSC 5522 read");
        terminal.feed(&write).expect("feed OSC 5522 write");
        feed_one_byte_at_a_time(&mut terminal, read);
        feed_one_byte_at_a_time(&mut terminal, &write);

        // A zero write limit fails each transaction with EFBIG before the callback, and a
        // missing read callback answers EPERM: only those statuses may reach the PTY.
        assert_no_clipboard_reply(&terminal, "OSC 5522");
        assert_eq!(
            terminal.context.clipboard_write_denied_count(),
            0,
            "an over-limit OSC 5522 write must fail before reaching the write callback"
        );
    }

    #[test]
    fn kitty_paste_events_mode_leaves_explicit_paste_encoding_unchanged() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create live native terminal");
        let before = terminal.encode_paste("Hello").expect("encode paste");
        let before_multiline = terminal.encode_paste("a\nb").expect("encode multiline");

        feed_one_byte_at_a_time(&mut terminal, b"\x1b[?5522h");

        assert_eq!(
            terminal.encode_paste("Hello").expect("encode paste"),
            before
        );
        assert_eq!(
            terminal.encode_paste("a\nb").expect("encode multiline"),
            before_multiline
        );
        assert_eq!(before, b"Hello");
        assert_no_clipboard_reply(&terminal, "mode 5522");
        assert!(
            pty_reply_bytes(&terminal).is_empty(),
            "enabling mode 5522 must not write anything to the PTY"
        );
    }

    #[test]
    fn release_render_caches_keeps_scrollback_and_selection_and_rebuilds_on_next_snapshot() {
        let mut terminal = NativeTerminal::new(20, 4).expect("create native terminal");
        for line in 0..40 {
            terminal.feed_str(&format!("line {line}\r\n")).unwrap();
        }
        terminal.feed_str("tail").unwrap();
        terminal.select_line_at(3).unwrap();
        let before = terminal.render_snapshot().unwrap();
        let selection_before = terminal.selection_range().unwrap();
        assert!(selection_before.is_some());
        assert!(terminal.render_handles.lock().is_some());

        terminal.release_render_caches();
        assert!(
            terminal.render_handles.lock().is_none(),
            "render handles are freed"
        );

        assert_eq!(terminal.selection_range().unwrap(), selection_before);
        assert!(
            !terminal.search_grid("line 0", true).unwrap().is_empty(),
            "the earliest scrollback line survives the release"
        );
        let after = terminal.render_snapshot().unwrap();
        assert!(
            terminal.render_handles.lock().is_some(),
            "the next snapshot rebuilds the handles"
        );
        assert_eq!(
            (0..after.rows as usize)
                .map(|row| after.row_text(row))
                .collect::<Vec<_>>(),
            (0..before.rows as usize)
                .map(|row| before.row_text(row))
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn render_snapshot_preserves_arc_row_sharing_across_clean_rows() {
        let mut terminal = NativeTerminal::new(20, 6).expect("create native terminal");
        terminal
            .feed_str("row0\r\nrow1\r\nrow2\r\n\x1b[1;1H")
            .unwrap();
        let first = terminal.render_snapshot().unwrap();
        // Mutate only row 0 with the cursor already on row 0 so rows 1..6 stay clean.
        terminal.feed_str("\x1b[1;1HROW0").unwrap();
        let second = terminal.render_snapshot().unwrap();
        assert!(!std::sync::Arc::ptr_eq(&first.grid[0], &second.grid[0]));
        for row in 1..6 {
            assert!(
                std::sync::Arc::ptr_eq(&first.grid[row], &second.grid[row]),
                "clean row {row} should share Arc across snapshots"
            );
        }
    }

    #[test]
    fn search_grid_prefilter_matches_unprefiltered_scan_across_edge_cases() {
        let mut term = NativeTerminal::new(10, 6).expect("create NativeTerminal");
        // Mix of soft-wrapped lines, CJK, Kelvin sign, Greek sigma, leading spaces, and blank rows.
        term.feed_str("abcdefghijKLM\r\n  Error  \r\nΟΣΑ K 東京\r\nplain line\r\n\r\n")
            .expect("feed");
        let total_rows = term.total_rows().expect("total_rows");
        let cols = term.cols().expect("cols");

        let cases = [
            ("ijKL", true),
            ("ijkl", false),
            ("Error", true),
            ("  Error  ", true),
            ("k", false),
            ("K", true),
            ("ος", false),
            ("東京", false),
            ("東京", true),
            ("   ", true),
            ("missing", false),
            ("missing", true),
        ];

        for (query, case_sensitive) in cases {
            let fast = term.search_grid(query, case_sensitive).unwrap();
            let normalized = if case_sensitive {
                query.to_owned()
            } else {
                query.to_lowercase()
            };
            let mut reference = Vec::new();
            crate::search::search_grid_range(
                term.handle,
                cols,
                0,
                total_rows.min(usize::from(u16::MAX) + 1),
                &normalized,
                case_sensitive,
                &mut reference,
            )
            .unwrap();
            assert_eq!(
                fast, reference,
                "parity mismatch for query={query:?} case_sensitive={case_sensitive}"
            );
        }
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_search_grid_prefilter() {
        let mut term = NativeTerminal::new(80, 24).expect("create NativeTerminal");
        let mut payload = String::new();
        for i in 0..2000 {
            if i == 1500 {
                payload.push_str("line 1500: CRITICAL_NEEDLE_k_東京 found here\r\n");
            } else {
                payload.push_str(&format!(
                    "line {i:04}: normal application log output with steady status ok\r\n"
                ));
            }
        }
        term.feed_str(&payload).expect("feed");
        let total_rows = term.total_rows().expect("total_rows");

        let iters = 20usize;
        let t0 = std::time::Instant::now();
        let mut total_matches = 0usize;
        for _ in 0..iters {
            total_matches += term
                .search_grid("CRITICAL_NEEDLE_k_東京", true)
                .unwrap()
                .len();
        }
        let elapsed = t0.elapsed();
        assert_eq!(total_matches, iters);
        println!(
            "10WH_BENCH search_grid rows={} iters={} total_ms={:.2} per_iter_us={:.1}",
            total_rows,
            iters,
            elapsed.as_secs_f64() * 1000.0,
            elapsed.as_secs_f64() * 1_000_000.0 / iters as f64
        );
    }

    #[test]
    fn osc_7_and_osc_9_9_report_pwd_through_single_terminal_parser() {
        let mut term = NativeTerminal::new(80, 24).expect("create NativeTerminal");
        assert_eq!(term.pwd().unwrap(), None);

        term.feed_str("\x1b]7;file://localhost/Users/dev/my%20repo\x07")
            .unwrap();
        let raw_osc7 = term.pwd().unwrap().expect("OSC 7 pwd");
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(&raw_osc7, Some("devbox"), false),
            Some(std::path::PathBuf::from("/Users/dev/my repo"))
        );
        // Foreign SSH/container host authorities must be rejected so remote shells never spoof CWD.
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(
                "file://remote-host/home/alice/repo",
                Some("devbox"),
                false
            ),
            None
        );
        // Local hostname (case-insensitive, short or FQDN) and case-insensitive scheme are accepted.
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(
                "FILE://DEVBOX.local/Users/dev/repo",
                Some("devbox"),
                false
            ),
            Some(std::path::PathBuf::from("/Users/dev/repo"))
        );

        term.feed_str("\x1b]9;9;C:\\Users\\Dev\\Project\x07")
            .unwrap();
        let raw_osc9 = term.pwd().unwrap().expect("OSC 9;9 pwd");
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(&raw_osc9, Some("WINBOX"), true),
            Some(std::path::PathBuf::from(r"C:\Users\Dev\Project"))
        );
        // Non-native paths and drive-relative paths (`C:foo`) are rejected.
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(&raw_osc9, Some("devbox"), false),
            None
        );
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host("C:relative", Some("WINBOX"), true),
            None
        );
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(
                "file://WINBOX/home/wsl/repo",
                Some("WINBOX"),
                true
            ),
            None
        );
        assert_eq!(
            NativeTerminal::parse_osc_pwd_for_host(
                "file://WINBOX/C:/Users/My%20Name/repo",
                Some("WINBOX"),
                true
            ),
            Some(std::path::PathBuf::from(r"C:\Users\My Name\repo"))
        );
    }

    #[test]
    fn ctrl_punctuation_chords_encode_control_bytes() {
        use crate::key::{KeyAction, KeyCode, KeyEvent, KeyModifiers};

        let mut term = NativeTerminal::new(80, 24).expect("create NativeTerminal");
        let cases: &[(KeyCode, bool, &[u8])] = &[
            (KeyCode::Character('['), false, &[0x1b]),
            (KeyCode::Character('\\'), false, &[0x1c]),
            (KeyCode::Character(']'), false, &[0x1d]),
            (KeyCode::Character('^'), true, &[0x1e]),
            (KeyCode::Character('_'), true, &[0x1f]),
            (KeyCode::Character('/'), false, &[0x1f]),
            (KeyCode::Character('?'), true, &[0x7f]),
            (KeyCode::Character('@'), true, &[0x00]),
            (KeyCode::Space, false, &[0x00]),
        ];
        for &(key, shift, expected) in cases {
            let encoded = term
                .encode_key(&KeyEvent {
                    key,
                    action: KeyAction::Press,
                    modifiers: KeyModifiers {
                        ctrl: true,
                        shift,
                        ..Default::default()
                    },
                    utf8: None,
                })
                .expect("encode ctrl chord");
            assert_eq!(
                encoded, expected,
                "Ctrl+{key:?} (shift={shift}) must encode control byte {expected:?}"
            );
        }
    }
}
