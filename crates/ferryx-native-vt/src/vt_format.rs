//! Serializes a terminal's active screen back into VT bytes that rebuild it in a fresh parser.

use std::ptr::NonNull;

use super::error::NativeTerminalError;
use super::queries::{
    query_cols, query_cursor_state, query_dec_mode_enabled, query_default_palette, query_palette,
    query_scrollback_rows,
};
use super::selection::screen_row_fills_and_wraps;
use super::sys::constants::GHOSTTY_FORMATTER_FORMAT_VT;
use super::sys::ffi::{
    ghostty_formatter_format_alloc, ghostty_formatter_free, ghostty_formatter_terminal_new,
    ghostty_free,
};
use super::sys::types::{
    GhosttyFormatter, GhosttyFormatterScreenExtra, GhosttyFormatterTerminalExtra,
    GhosttyFormatterTerminalOptions, GhosttyTerminalImpl,
};

#[derive(Clone, Copy, Default)]
struct Extras {
    leading: bool,
    trailing: bool,
    /// Where the cursor is, as part of `trailing`.
    cursor: bool,
}

fn format(
    handle: NonNull<GhosttyTerminalImpl>,
    extras: Extras,
) -> Result<Vec<u8>, NativeTerminalError> {
    let options = GhosttyFormatterTerminalOptions {
        size: std::mem::size_of::<GhosttyFormatterTerminalOptions>(),
        emit: GHOSTTY_FORMATTER_FORMAT_VT,
        // One emitted line per grid row keeps the replayed row count exact.
        unwrap: false,
        trim: false,
        extra: GhosttyFormatterTerminalExtra {
            size: std::mem::size_of::<GhosttyFormatterTerminalExtra>(),
            palette: false,
            modes: extras.leading,
            scrolling_region: extras.trailing,
            tabstops: extras.leading,
            pwd: extras.trailing,
            keyboard: extras.trailing,
            screen: GhosttyFormatterScreenExtra {
                size: std::mem::size_of::<GhosttyFormatterScreenExtra>(),
                cursor: extras.cursor,
                style: extras.trailing,
                hyperlink: extras.trailing,
                protection: extras.trailing,
                kitty_keyboard: extras.trailing,
                charsets: extras.trailing,
            },
        },
        selection: std::ptr::null(),
    };
    let mut formatter: GhosttyFormatter = std::ptr::null_mut();
    // SAFETY: Category: Foreign Handle Allocation.
    // Invariant: handle is a live terminal that outlives the formatter freed below; options is
    // fully initialized with matching struct sizes; the out pointer is valid stack storage.
    let result = unsafe {
        ghostty_formatter_terminal_new(std::ptr::null(), &mut formatter, handle.as_ptr(), options)
    };
    NativeTerminalError::from_c_result(result, "ghostty_formatter_terminal_new")?;
    struct Guard(GhosttyFormatter);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: the formatter came from ghostty_formatter_terminal_new and is freed once.
            unsafe { ghostty_formatter_free(self.0) };
        }
    }
    let formatter = Guard(formatter);

    let mut ptr = std::ptr::null_mut();
    let mut len = 0usize;
    // SAFETY: Category: Foreign Allocated Buffer Extraction.
    // Invariant: formatter is live; null allocator selects the default; outputs are stack storage.
    let result = unsafe {
        ghostty_formatter_format_alloc(formatter.0, std::ptr::null(), &mut ptr, &mut len)
    };
    NativeTerminalError::from_c_result(result, "ghostty_formatter_format_alloc")?;
    if len == 0 {
        return Ok(Vec::new());
    }
    if ptr.is_null() {
        return Err(NativeTerminalError::InvalidValue(
            "formatter returned null pointer with non-zero length".to_string(),
        ));
    }
    // SAFETY: Category: Foreign Buffer Extraction. ptr is valid for len bytes until freed below.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec();
    // SAFETY: Category: Foreign Resource Deallocation. Exact allocation from the default allocator.
    unsafe { ghostty_free(std::ptr::null(), ptr, len) };
    Ok(bytes)
}

/// VT bytes that rebuild this terminal's scrollback, active screen, modes, and cursor in a fresh
/// parser. In one of the same size the replayed grid is aligned to the original row for row. One of
/// another height shows the same rows from the top of the screen, or the last ones that fit, and one
/// of another width wraps them again.
///
/// The formatter writes one grid row per line and cannot tell history from screen. Filling the
/// screen with newlines up to this terminal's height would push its rows out of a shorter one, so
/// the history is scrolled off by itself and the cursor is placed from the last row written.
/// In a narrower terminal, rows below the cursor that wrap put it lower than it was.
pub fn reconstruction_bytes(
    handle: NonNull<GhosttyTerminalImpl>,
) -> Result<Vec<u8>, NativeTerminalError> {
    let content = format(handle, Extras::default())?;
    let leading_and_content = format(
        handle,
        Extras {
            leading: true,
            ..Extras::default()
        },
    )?;
    let trailing = |cursor: bool| {
        format(
            handle,
            Extras {
                trailing: true,
                cursor,
                ..Extras::default()
            },
        )?
        .strip_prefix(content.as_slice())
        .map(<[u8]>::to_vec)
        .ok_or_else(content_differs)
    };
    let leading = leading_and_content
        .strip_suffix(content.as_slice())
        .ok_or_else(content_differs)?;

    let history = query_scrollback_rows(handle)?;
    let cursor = query_cursor_state(handle)?;
    let cols = usize::from(query_cols(handle)?);
    let autowrap = query_dec_mode_enabled(handle, DECAWM)?;
    let mut lines: Vec<&[u8]> = content
        .split(|byte| *byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .collect();
    // Blank rows below the cursor say nothing; the history is complete and the cursor has a row.
    let needed = history + usize::from(cursor.y) + 1;
    let written = lines.iter().rposition(|line| !line.is_empty());
    lines.resize(needed.max(written.map_or(0, |row| row + 1)), b"");
    // A wrapped row fills its line, so the next one continues it without a line break.
    let continues = |row: usize| -> Result<bool, NativeTerminalError> {
        // Shorter than its columns, less the one a wide character did not fit in.
        if !autowrap || lines[row].len() + 1 < cols {
            return Ok(false);
        }
        screen_row_fills_and_wraps(handle, row as u32, (cols - 1) as u16)
    };

    // ED 22 moves the rows with text into the history, whatever they wrapped to, and leaves blank
    // ones behind, which take one row at any width.
    let blank_end = lines[..history]
        .iter()
        .rev()
        .take_while(|line| shows_nothing(line))
        .count();

    let mut out = Vec::with_capacity(leading.len() + content.len() + 256);
    push_changed_palette(&mut out, handle)?;
    out.extend_from_slice(leading);
    for (row, line) in lines.iter().enumerate() {
        out.extend_from_slice(line);
        if row + 1 == history {
            // DECSC and DECRC keep the style the next row starts with, which would fill the rows
            // scrolled in. One SU stops at the height of the screen, as it must: more blank rows
            // than that scrolled into the history when they were written.
            out.extend_from_slice(b"\x1b7\x1b[0m\x1b[22J");
            if blank_end > 0 {
                out.extend_from_slice(format!("\x1b[{blank_end}S").as_bytes());
            }
            out.extend_from_slice(b"\x1b8\x1b[H");
        } else if row + 1 < lines.len() && !continues(row)? {
            out.extend_from_slice(b"\r\n");
        }
    }
    let rest = trailing(false)?;
    // A scroll region counts in rows of this screen, and a pending wrap needs its cell again.
    if cursor.pending_wrap || sets_margins(&rest) {
        out.extend_from_slice(&trailing(true)?);
        return Ok(out);
    }
    let below = lines.len() - 1 - history - usize::from(cursor.y);
    if below > 0 {
        out.extend_from_slice(format!("\x1b[{below}A").as_bytes());
    }
    out.extend_from_slice(format!("\x1b[{}G", cursor.x + 1).as_bytes());
    out.extend_from_slice(&rest);
    Ok(out)
}

/// The mode that moves output past the last column to the next row.
const DECAWM: u16 = 7;

fn content_differs() -> NativeTerminalError {
    NativeTerminalError::InvalidValue("formatter content differs between passes".to_string())
}

/// Whether a formatted line only changes the style. One that erases cells with a background color
/// (ECH) shows that color, and ED 22 moves it into the history like text.
fn shows_nothing(line: &[u8]) -> bool {
    let mut rest = line;
    while let Some(sequence) = rest.strip_prefix(b"\x1b[") {
        let Some(end) = sequence
            .iter()
            .position(|byte| (0x40..=0x7e).contains(byte))
        else {
            return false;
        };
        if sequence[end] != b'm' {
            return false;
        }
        rest = &sequence[end + 1..];
    }
    rest.is_empty()
}

/// Whether the state after the content starts with DECSTBM or DECSLRM.
fn sets_margins(trailing: &[u8]) -> bool {
    trailing
        .strip_prefix(b"\x1b[")
        .and_then(|rest| rest.iter().find(|byte| !matches!(byte, b'0'..=b'9' | b';')))
        .is_some_and(|end| matches!(end, b'r' | b's'))
}

/// Only what a program changed: the other colors are the theme of whoever shows the screen.
fn push_changed_palette(
    out: &mut Vec<u8>,
    handle: NonNull<GhosttyTerminalImpl>,
) -> Result<(), NativeTerminalError> {
    let shown = query_palette(handle)?;
    let default = query_default_palette(handle)?;
    for (index, (color, default)) in shown.iter().zip(&default).enumerate() {
        if color != default {
            let (r, g, b) = (color.r, color.g, color.b);
            out.extend_from_slice(
                format!("\x1b]4;{index};rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\").as_bytes(),
            );
        }
    }
    Ok(())
}
