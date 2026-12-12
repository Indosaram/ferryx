//! Terminal handle allocation, callback registration, and teardown lifecycle.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64};

use super::bell::{
    terminal_bell_callback, terminal_color_scheme_callback, terminal_size_callback,
    terminal_title_changed_callback, terminal_write_pty_callback, TerminalContext,
};
use super::error::NativeTerminalError;
use super::sys::constants::{
    GHOSTTY_TERMINAL_OPT_BELL, GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
    GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES, GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
    GHOSTTY_TERMINAL_OPT_SIZE, GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
    GHOSTTY_TERMINAL_OPT_USERDATA, GHOSTTY_TERMINAL_OPT_WRITE_PTY,
};
use super::sys::ffi::{ghostty_terminal_free, ghostty_terminal_new, ghostty_terminal_set};
use super::sys::types::{GhosttyTerminal, GhosttyTerminalImpl};

/// Allocates a new native terminal and registers callbacks transactionally.
pub fn create_native_terminal(
    cols: u16,
    rows: u16,
) -> Result<(NonNull<GhosttyTerminalImpl>, Box<TerminalContext>), NativeTerminalError> {
    if cols == 0 || rows == 0 {
        return Err(NativeTerminalError::InvalidDimensions(cols, rows));
    }

    super::png_decoder::install()?;
    let mut raw_term: GhosttyTerminal = std::ptr::null_mut();

    // SAFETY: Category: Foreign Handle Allocation.
    // Invariant: Null allocator selects libghostty-vt default. &mut raw_term is a valid stack pointer.
    let result = unsafe { ghostty_terminal_new(std::ptr::null(), &mut raw_term, cols, rows) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_new")?;

    let non_null = NonNull::new(raw_term).ok_or_else(|| {
        NativeTerminalError::InvalidValue(
            "ghostty_terminal_new returned null pointer despite success status".to_string(),
        )
    })?;

    let image_limit = super::png_decoder::IMAGE_LIMIT as u64;
    // SAFETY: The live terminal copies this u64 option synchronously. File,
    // temporary-file and shared-memory media remain disabled by default.
    let result = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            super::sys::kitty::STORAGE_LIMIT,
            (&image_limit as *const u64).cast(),
        )
    };
    if let Err(error) = NativeTerminalError::from_c_result(result, "set(KittyImageStorageLimit)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(error);
    }

    let context = Box::new(TerminalContext {
        bell_counter: AtomicU64::new(0),
        title_updated: AtomicBool::new(false),
        pty_writes_suppressed: AtomicBool::new(false),
        remote_generation: parking_lot::Mutex::new(None),
        write_pty_buffer: parking_lot::Mutex::new(Vec::new()),
        pty_write_tx: parking_lot::Mutex::new(None),
        cell_width: AtomicU32::new(0),
        cell_height: AtomicU32::new(0),
        rows: AtomicU16::new(rows),
        cols: AtomicU16::new(cols),
        program_status_sink: parking_lot::Mutex::new(None),
        program_status_muted: AtomicBool::new(false),
        program_status_reply_capture: AtomicBool::new(false),
        program_status_replies: parking_lot::Mutex::new(Vec::new()),
    });
    let userdata_ptr = (&*context) as *const TerminalContext as *const c_void;

    // SAFETY: Category: Foreign Option Configuration.
    // Invariant: non_null is valid initialized terminal handle; userdata_ptr points to heap-pinned context.
    let reg_userdata = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_USERDATA,
            userdata_ptr,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_userdata, "set(OPT_USERDATA)") {
        // SAFETY: Clean up allocated foreign handle on registration failure.
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    let reg_bell = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_BELL,
            terminal_bell_callback as *const c_void,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_bell, "set(OPT_BELL)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    let reg_title = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
            terminal_title_changed_callback as *const c_void,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_title, "set(OPT_TITLE_CHANGED)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    let reg_write_pty = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_WRITE_PTY,
            terminal_write_pty_callback as *const c_void,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_write_pty, "set(OPT_WRITE_PTY)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    let reg_color_scheme = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
            terminal_color_scheme_callback as *const c_void,
        )
    };
    if let Err(e) =
        NativeTerminalError::from_c_result(reg_color_scheme, "set(OPT_COLOR_SCHEME)")
    {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    let reg_size = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_SIZE,
            terminal_size_callback as *const c_void,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_size, "set(OPT_SIZE)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    // By default, libghostty-vt sets max_scrollback_bytes to 10,000 (~10 KiB),
    // which prematurely prunes scrollback after only ~300-500 lines.
    // This daemon therefore never leaves the byte option at that default and never
    // leaves it unset either: an unset byte limit is what let 71 sessions reach a measured
    // 6.6 GiB peak. `terminal::NATIVE_SCROLLBACK_CEILING_BYTES` (the 64 MiB per-session cap,
    // not the whole daemon budget; the 50,000-line limit below still applies beneath it)
    // supplies the cap instead, and every per-session ceiling derived from it is kept
    // strictly above the 10 KiB default so the pruning that motivated this stays gone.
    // The output hub narrows this to the session's own share of the daemon-wide
    // scrollback budget once the session is registered.
    let scrollback_bytes = crate::terminal::NATIVE_SCROLLBACK_CEILING_BYTES;
    let reg_bytes = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_BYTES,
            &scrollback_bytes as *const usize as *const c_void,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_bytes, "set(OPT_SCROLLBACK_MAX_BYTES)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    let default_lines: usize = crate::terminal::DEFAULT_SCROLLBACK_LINES;
    let reg_lines = unsafe {
        ghostty_terminal_set(
            non_null.as_ptr(),
            GHOSTTY_TERMINAL_OPT_SCROLLBACK_MAX_LINES,
            &default_lines as *const usize as *const c_void,
        )
    };
    if let Err(e) = NativeTerminalError::from_c_result(reg_lines, "set(OPT_SCROLLBACK_MAX_LINES)") {
        unsafe { ghostty_terminal_free(non_null.as_ptr()) };
        return Err(e);
    }

    Ok((non_null, context))
}

/// Detaches callbacks and deallocates the foreign terminal handle.
pub fn teardown_native_terminal(handle: NonNull<GhosttyTerminalImpl>) {
    // Program status callbacks dereference userdata, so they go before it is cleared.
    super::program_status::unregister(handle);
    // SAFETY: Category: Foreign Resource Deallocation & Callback Lifetime.
    // Invariant: Unset foreign callbacks so terminal never dereferences context after it is deallocated.
    unsafe {
        let null_ptr: *const c_void = std::ptr::null();
        let _ = ghostty_terminal_set(handle.as_ptr(), GHOSTTY_TERMINAL_OPT_BELL, null_ptr);
        let _ = ghostty_terminal_set(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_OPT_TITLE_CHANGED,
            null_ptr,
        );
        let _ = ghostty_terminal_set(handle.as_ptr(), GHOSTTY_TERMINAL_OPT_WRITE_PTY, null_ptr);
        let _ = ghostty_terminal_set(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_OPT_COLOR_SCHEME,
            null_ptr,
        );
        let _ = ghostty_terminal_set(handle.as_ptr(), GHOSTTY_TERMINAL_OPT_SIZE, null_ptr);
        let _ = ghostty_terminal_set(handle.as_ptr(), GHOSTTY_TERMINAL_OPT_USERDATA, null_ptr);
        ghostty_terminal_free(handle.as_ptr());
    }
}
