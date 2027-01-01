//! Safe terminal selection helpers.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::sync::LazyLock;

use regex::Regex;

use super::error::NativeTerminalError;
use super::guards::{SelectionGestureEventGuard, SelectionGestureGuard};
use super::mouse::{MouseAction, MouseButton, MouseEvent};
use super::search::{cell_wide, screen_cell_text};
use super::snapshot::CellWide;
use super::sys::ffi::{
    ghostty_free, ghostty_grid_ref_hyperlink_uri, ghostty_grid_ref_row, ghostty_row_get,
    ghostty_selection_gesture_event, ghostty_selection_gesture_event_new,
    ghostty_selection_gesture_event_set, ghostty_selection_gesture_get,
    ghostty_selection_gesture_new, ghostty_selection_gesture_reset, ghostty_terminal_get,
    ghostty_terminal_grid_ref, ghostty_terminal_point_from_grid_ref, ghostty_terminal_select_all,
    ghostty_terminal_select_line, ghostty_terminal_select_word,
    ghostty_terminal_selection_format_alloc, ghostty_terminal_selection_ordered,
    ghostty_terminal_set,
};
use super::sys::types::{
    GhosttyGridRef, GhosttyPoint, GhosttyPointCoordinate, GhosttyPointValue, GhosttyRow,
    GhosttySelection, GhosttySelectionGesture, GhosttySelectionGestureEvent,
    GhosttySelectionGestureGeometry, GhosttySurfacePosition, GhosttyTerminalImpl,
    GhosttyTerminalSelectLineOptions, GhosttyTerminalSelectWordOptions,
    GhosttyTerminalSelectionFormatOptions, GHOSTTY_FORMATTER_FORMAT_PLAIN, GHOSTTY_NO_VALUE,
    GHOSTTY_OUT_OF_SPACE, GHOSTTY_POINT_TAG_SCREEN, GHOSTTY_POINT_TAG_VIEWPORT,
    GHOSTTY_ROW_DATA_WRAP, GHOSTTY_ROW_DATA_WRAP_CONTINUATION,
    GHOSTTY_SELECTION_GESTURE_DATA_ANCHOR, GHOSTTY_SELECTION_GESTURE_DATA_CLICK_COUNT,
    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_GEOMETRY, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_POSITION,
    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF, GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REPEAT_DISTANCE,
    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REPEAT_INTERVAL_NS,
    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_TIME_NS, GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_DRAG,
    GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_PRESS, GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_RELEASE,
    GHOSTTY_SELECTION_ORDER_FORWARD, GHOSTTY_SUCCESS, GHOSTTY_TERMINAL_DATA_SELECTION,
    GHOSTTY_TERMINAL_OPT_SELECTION,
};
use super::url::{url_span_at, WIDE_SCRIPT_CLASS};

fn viewport_ref(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u16,
) -> Result<GhosttyGridRef, NativeTerminalError> {
    let point = GhosttyPoint {
        tag: GHOSTTY_POINT_TAG_VIEWPORT,
        value: GhosttyPointValue {
            coordinate: GhosttyPointCoordinate {
                x: col,
                y: u32::from(row),
            },
        },
    };
    let mut grid_ref = GhosttyGridRef::default();
    // SAFETY: Category: Foreign Grid Reference Extraction.
    // Invariant: handle is live; point is initialized; out grid_ref is valid writable stack storage.
    let result = unsafe { ghostty_terminal_grid_ref(handle.as_ptr(), point, &mut grid_ref) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_grid_ref(Viewport)")?;
    Ok(grid_ref)
}

pub(super) fn screen_ref(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u32,
) -> Result<GhosttyGridRef, NativeTerminalError> {
    let point = GhosttyPoint {
        tag: GHOSTTY_POINT_TAG_SCREEN,
        value: GhosttyPointValue {
            coordinate: GhosttyPointCoordinate { x: col, y: row },
        },
    };
    let mut grid_ref = GhosttyGridRef::default();
    // SAFETY: Category: Foreign Grid Reference Extraction.
    // Invariant: handle is live; point is initialized; out grid_ref is valid writable stack storage.
    let result = unsafe { ghostty_terminal_grid_ref(handle.as_ptr(), point, &mut grid_ref) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_grid_ref(Screen)")?;
    Ok(grid_ref)
}

fn screen_point(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: &GhosttyGridRef,
    context: &'static str,
) -> Result<GhosttyPointCoordinate, NativeTerminalError> {
    let mut point = GhosttyPointCoordinate::default();
    // SAFETY: Category: Foreign Grid Coordinate Conversion.
    // Invariant: grid_ref is a fresh snapshot from this terminal; output is writable stack storage.
    let result = unsafe {
        ghostty_terminal_point_from_grid_ref(
            handle.as_ptr(),
            grid_ref,
            GHOSTTY_POINT_TAG_SCREEN,
            &mut point,
        )
    };
    NativeTerminalError::from_c_result(result, context)?;
    Ok(point)
}

fn install_selection(
    handle: NonNull<GhosttyTerminalImpl>,
    selection: &GhosttySelection,
) -> Result<(), NativeTerminalError> {
    // SAFETY: Category: Foreign Selection Installation.
    // Invariant: selection refs were produced by this terminal and remain valid until this synchronous mutation.
    let result = unsafe {
        ghostty_terminal_set(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_OPT_SELECTION,
            selection as *const GhosttySelection as *const c_void,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_set(Selection)")
}

pub fn select_all(handle: NonNull<GhosttyTerminalImpl>) -> Result<(), NativeTerminalError> {
    let mut selection = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Extraction.
    // Invariant: handle is live and out selection is initialized writable stack storage.
    let result = unsafe { ghostty_terminal_select_all(handle.as_ptr(), &mut selection) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_select_all")?;
    install_selection(handle, &selection)
}

fn word_selection(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: GhosttyGridRef,
) -> Result<GhosttySelection, NativeTerminalError> {
    let options = GhosttyTerminalSelectWordOptions {
        size: std::mem::size_of::<GhosttyTerminalSelectWordOptions>(),
        grid_ref,
        boundary_codepoints: std::ptr::null(),
        boundary_codepoints_len: 0,
    };
    let mut selection = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Extraction.
    // Invariant: options contains a fresh ref from this terminal and default boundary pointers are null with zero length.
    let result = unsafe { ghostty_terminal_select_word(handle.as_ptr(), &options, &mut selection) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_select_word")?;
    Ok(selection)
}

pub fn select_word_at(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u16,
) -> Result<(), NativeTerminalError> {
    let selection = word_selection(handle, viewport_ref(handle, col, row)?)?;
    install_selection(handle, &selection)
}

pub fn select_line_at(
    handle: NonNull<GhosttyTerminalImpl>,
    row: u16,
) -> Result<(), NativeTerminalError> {
    let options = GhosttyTerminalSelectLineOptions {
        size: std::mem::size_of::<GhosttyTerminalSelectLineOptions>(),
        grid_ref: viewport_ref(handle, 0, row)?,
        whitespace: std::ptr::null(),
        whitespace_len: 0,
        semantic_prompt_boundary: false,
    };
    let mut selection = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Extraction.
    // Invariant: options contains a fresh ref from this terminal and default whitespace pointers are null with zero length.
    let result = unsafe { ghostty_terminal_select_line(handle.as_ptr(), &options, &mut selection) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_select_line")?;
    install_selection(handle, &selection)
}

/// Select an arbitrary cell range given in screen (scrollback-inclusive) coordinates.
///
/// `start` and `end` are inclusive `(col, row)` cells; their order does not matter.
/// With `rectangle` the selection is the column block between the two cells instead of
/// the reading-order span. Coordinates outside the grid are rejected with a typed error.
pub fn select_range(
    handle: NonNull<GhosttyTerminalImpl>,
    start: (u16, u32),
    end: (u16, u32),
    rectangle: bool,
) -> Result<(), NativeTerminalError> {
    let cols = super::queries::query_cols(handle)?;
    let total_rows = super::queries::query_total_rows(handle)?;
    for (col, row) in [start, end] {
        if col >= cols || row as usize >= total_rows {
            return Err(NativeTerminalError::InvalidValue(format!(
                "selection cell ({col}, {row}) is outside the {cols}x{total_rows} screen"
            )));
        }
    }
    let selection = GhosttySelection {
        size: std::mem::size_of::<GhosttySelection>(),
        start: screen_ref(handle, start.0, start.1)?,
        end: screen_ref(handle, end.0, end.1)?,
        rectangle,
    };
    install_selection(handle, &selection)
}

/// Untracked reference to the last screen row plus that row's screen index.
///
/// Paired with [`screen_anchor_row`] after a VT write to measure how many rows were
/// dropped from the top of the screen: rows only ever leave from the top, so the anchor's
/// screen row moves up by exactly the dropped count.
pub fn bottom_screen_anchor(
    handle: NonNull<GhosttyTerminalImpl>,
) -> Result<(GhosttyGridRef, u32), NativeTerminalError> {
    let total_rows = super::queries::query_total_rows(handle)?;
    let row = u32::try_from(total_rows.saturating_sub(1)).map_err(|_| {
        NativeTerminalError::InvalidValue("screen row count exceeds u32".to_string())
    })?;
    Ok((screen_ref(handle, 0, row)?, row))
}

/// Current screen row of an anchor taken by [`bottom_screen_anchor`], or `None` when the
/// anchored page no longer belongs to the active screen.
pub fn screen_anchor_row(
    handle: NonNull<GhosttyTerminalImpl>,
    anchor: &GhosttyGridRef,
) -> Option<u32> {
    // ghostty_terminal_point_from_grid_ref only compares the anchor's page pointer against the
    // live page list (it never dereferences it), so a ref whose page was pruned resolves to
    // NoValue instead of reading freed memory.
    screen_point(
        handle,
        anchor,
        "ghostty_terminal_point_from_grid_ref(PruneAnchor)",
    )
    .ok()
    .map(|point| point.y)
}

fn format_selection(
    handle: NonNull<GhosttyTerminalImpl>,
    selection: Option<&GhosttySelection>,
    trim: bool,
) -> Result<Option<String>, NativeTerminalError> {
    let options = GhosttyTerminalSelectionFormatOptions {
        size: std::mem::size_of::<GhosttyTerminalSelectionFormatOptions>(),
        emit: GHOSTTY_FORMATTER_FORMAT_PLAIN,
        unwrap: true,
        trim,
        selection: selection
            .map(|s| s as *const GhosttySelection)
            .unwrap_or(std::ptr::null()),
    };
    let mut ptr = std::ptr::null_mut();
    let mut len = 0usize;
    // SAFETY: Category: Foreign Allocated Buffer Extraction.
    // Invariant: null allocator selects default; out pointer and length are valid stack storage.
    let result = unsafe {
        ghostty_terminal_selection_format_alloc(
            handle.as_ptr(),
            std::ptr::null(),
            options,
            &mut ptr,
            &mut len,
        )
    };
    if result == GHOSTTY_NO_VALUE {
        return Ok(None);
    }
    NativeTerminalError::from_c_result(result, "ghostty_terminal_selection_format_alloc")?;

    let bytes = if len == 0 {
        Vec::new()
    } else {
        if ptr.is_null() {
            return Err(NativeTerminalError::InvalidValue(
                "selection formatter returned null pointer with non-zero length".to_string(),
            ));
        }
        // SAFETY: Category: Foreign Buffer Extraction.
        // Invariant: successful allocation returned ptr valid for len bytes until ghostty_free below.
        unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
    };

    // SAFETY: Category: Foreign Resource Deallocation.
    // Invariant: ptr and len are exactly the allocation returned by the default Ghostty allocator.
    unsafe { ghostty_free(std::ptr::null(), ptr, len) };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| NativeTerminalError::InvalidUtf8(error.to_string()))
}

pub fn selection_text(
    handle: NonNull<GhosttyTerminalImpl>,
) -> Result<Option<String>, NativeTerminalError> {
    format_selection(handle, None, true)
}

/// Plain text of one grid row in screen coordinates (scrollback first), trailing blanks trimmed.
pub fn screen_row_text(
    handle: NonNull<GhosttyTerminalImpl>,
    row: u32,
) -> Result<String, NativeTerminalError> {
    let cols = super::queries::query_cols(handle)?;
    let selection = GhosttySelection {
        start: screen_ref(handle, 0, row)?,
        end: screen_ref(handle, cols.saturating_sub(1), row)?,
        ..GhosttySelection::default()
    };
    Ok(format_selection(handle, Some(&selection), true)?.unwrap_or_default())
}

type LogicalLineCells = (String, Vec<(u16, u32)>);

/// Screen-coordinate text of the logical (soft-wrap aware) line containing `grid_ref`,
/// paired with the screen cell each character came from.
///
/// Returns `None` when the pressed cell has no selectable line content.
fn logical_line_cells(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: GhosttyGridRef,
) -> Result<Option<LogicalLineCells>, NativeTerminalError> {
    let options = GhosttyTerminalSelectLineOptions {
        size: std::mem::size_of::<GhosttyTerminalSelectLineOptions>(),
        grid_ref,
        whitespace: std::ptr::null(),
        whitespace_len: 0,
        semantic_prompt_boundary: false,
    };
    let mut selection = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Extraction.
    // Invariant: options holds a fresh ref from this terminal; default whitespace is null with zero length.
    let result = unsafe { ghostty_terminal_select_line(handle.as_ptr(), &options, &mut selection) };
    if result == GHOSTTY_NO_VALUE {
        return Ok(None);
    }
    NativeTerminalError::from_c_result(result, "ghostty_terminal_select_line(UrlSpan)")?;

    let mut ordered = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Ordering.
    // Invariant: selection is a fresh snapshot from this terminal and no mutation has occurred.
    let result = unsafe {
        ghostty_terminal_selection_ordered(
            handle.as_ptr(),
            &selection,
            GHOSTTY_SELECTION_ORDER_FORWARD,
            &mut ordered,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_selection_ordered(UrlSpan)")?;

    let start = screen_point(
        handle,
        &ordered.start,
        "ghostty_terminal_point_from_grid_ref(UrlSpanStart)",
    )?;
    let end = screen_point(
        handle,
        &ordered.end,
        "ghostty_terminal_point_from_grid_ref(UrlSpanEnd)",
    )?;

    let cols = super::queries::query_cols(handle)?;
    // Bound the scan: a soft-wrapped logical line can span many rows, and this runs
    // per double-click press. URLs never need more than a few rows of context.
    const MAX_URL_SCAN_ROWS: u32 = 8;
    let pressed = screen_point(
        handle,
        &grid_ref,
        "ghostty_terminal_point_from_grid_ref(UrlSpanPressedRow)",
    )?;
    let first_row = start.y.max(pressed.y.saturating_sub(MAX_URL_SCAN_ROWS));
    let last_row = end.y.min(pressed.y.saturating_add(MAX_URL_SCAN_ROWS));

    let mut text = String::new();
    let mut positions: Vec<(u16, u32)> = Vec::new();
    for row in first_row..=last_row {
        let first_col = if row == start.y { start.x } else { 0 };
        let last_col = if row == end.y {
            end.x
        } else {
            cols.saturating_sub(1)
        };
        for col in first_col..=last_col {
            let cell = screen_cell_text(handle, col, row)?;
            for ch in cell.chars() {
                text.push(ch);
                positions.push((col, row));
            }
        }
    }

    if positions.is_empty() {
        return Ok(None);
    }
    Ok(Some((text, positions)))
}

/// Derive a selection covering the whole URL under `grid_ref`.
///
/// Ghostty's word selection treats `:` as a word boundary and stops at the first
/// one, so a double click inside `https://host/path` yields only a fragment. A
/// terminal is expected to select the entire URL, so this widens the selection
/// to the URL span when the pressed cell is inside one.
fn url_selection_at(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: GhosttyGridRef,
) -> Result<Option<GhosttySelection>, NativeTerminalError> {
    let pressed = screen_point(
        handle,
        &grid_ref,
        "ghostty_terminal_point_from_grid_ref(UrlSpanPressed)",
    )?;
    // A spacer carries no text of its own: a press on it belongs to its wide glyph.
    let pressed_cell = match cell_wide(&grid_ref)? {
        CellWide::SpacerTail => (pressed.x.saturating_sub(1), pressed.y),
        CellWide::SpacerHead => (0, pressed.y.saturating_add(1)),
        CellWide::Narrow | CellWide::Wide => (pressed.x, pressed.y),
    };
    let Some((text, positions)) = logical_line_cells(handle, grid_ref)? else {
        return Ok(None);
    };
    let Some(pressed_index) = positions.iter().position(|&cell| cell == pressed_cell) else {
        return Ok(None);
    };

    let Some((span_start, span_end)) = url_span_at(&text, pressed_index) else {
        return Ok(None);
    };
    let (start_col, start_row) = positions[span_start];
    let (end_col, end_row) = positions[span_end - 1];
    let mut end = screen_ref(handle, end_col, end_row)?;
    if cell_wide(&end)? == CellWide::Wide {
        // The selection covers both cells of a final wide glyph.
        end = screen_ref(handle, end_col + 1, end_row)?;
    }

    Ok(Some(GhosttySelection {
        size: std::mem::size_of::<GhosttySelection>(),
        start: screen_ref(handle, start_col, start_row)?,
        end,
        rectangle: false,
    }))
}

/// True for scripts written without spaces between words and particles (Hangul, CJK,
/// kana, fullwidth forms). Ghostty's word selection only splits on boundary
/// codepoints, so `matrix부` would otherwise select as one word.
fn is_wide_script(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x1100..=0x11FF
            | 0x2E80..=0x9FFF
            | 0xA960..=0xA97F
            | 0xAC00..=0xD7FF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x3FFFF
    )
}

/// A file name containing wide script, optionally followed by an attached particle or
/// sentence punctuation: `보고서_최종.txt는` captures `보고서_최종.txt`.
static FILE_NAME_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(.*[^./\\]\.[A-Za-z][A-Za-z0-9]{{0,9}})(?:[{WIDE_SCRIPT_CLASS}][^/\\]*|[.!?]+)?$"
    ))
    .expect("file name pattern is a valid regex")
});

/// Index range `[start, end)` to select inside a Ghostty word for a press on `pressed`.
///
/// `cells` holds the leading character of each cell; `None` is a blank cell, such as a
/// wide glyph's spacer, which belongs to the cell before it. A file name stays whole even
/// when it mixes scripts; anything else is cut to the same-script run.
fn word_span(cells: &[Option<char>], pressed: usize) -> (usize, usize) {
    let classes: Vec<Option<bool>> = cells.iter().map(|cell| cell.map(is_wide_script)).collect();
    if classes.contains(&Some(true)) {
        let text: String = cells.iter().flatten().collect();
        let name_chars = FILE_NAME_PATTERN
            .captures(&text)
            .and_then(|captures| captures.get(1))
            .map(|name| name.as_str().chars().count());
        if let Some(name_chars) = name_chars {
            let end = cells
                .iter()
                .enumerate()
                .filter(|(_, cell)| cell.is_some())
                .nth(name_chars)
                .map_or(cells.len(), |(index, _)| index);
            if pressed < end {
                return (0, end);
            }
            let (run_start, run_end) = script_run(&classes[end..], pressed - end);
            return (end + run_start, end + run_end);
        }
    }
    script_run(&classes, pressed)
}

/// Index range `[start, end)` of the same-script run containing `pressed`.
///
/// `classes` holds one entry per cell; `None` (a blank cell, such as a wide glyph's
/// spacer) takes the class of the cell before it.
fn script_run(classes: &[Option<bool>], pressed: usize) -> (usize, usize) {
    let mut resolved = Vec::with_capacity(classes.len());
    let mut last = classes.iter().flatten().next().copied().unwrap_or(false);
    for class in classes {
        if let Some(class) = class {
            last = *class;
        }
        resolved.push(last);
    }
    let target = resolved[pressed];
    let mut start = pressed;
    while start > 0 && resolved[start - 1] == target {
        start -= 1;
    }
    let mut end = pressed + 1;
    while end < resolved.len() && resolved[end] == target {
        end += 1;
    }
    (start, end)
}

/// Narrow a double-click word selection to the file name or script run under `grid_ref`,
/// so a double click on `matrix` in `matrix부` selects only `matrix`.
fn narrowed_word_selection(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: GhosttyGridRef,
    selection: &GhosttySelection,
) -> Result<Option<GhosttySelection>, NativeTerminalError> {
    let mut ordered = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Ordering.
    // Invariant: selection is a fresh snapshot from this terminal and no mutation has occurred.
    let result = unsafe {
        ghostty_terminal_selection_ordered(
            handle.as_ptr(),
            selection,
            GHOSTTY_SELECTION_ORDER_FORWARD,
            &mut ordered,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_selection_ordered(ScriptRun)")?;
    let start = screen_point(
        handle,
        &ordered.start,
        "ghostty_terminal_point_from_grid_ref(ScriptRunStart)",
    )?;
    let end = screen_point(
        handle,
        &ordered.end,
        "ghostty_terminal_point_from_grid_ref(ScriptRunEnd)",
    )?;
    let pressed = screen_point(
        handle,
        &grid_ref,
        "ghostty_terminal_point_from_grid_ref(ScriptRunPressed)",
    )?;
    // Same bound as the URL scan: a word never needs more than a few wrapped rows.
    const MAX_WORD_SCAN_ROWS: u32 = 8;
    if end.y.saturating_sub(start.y) > MAX_WORD_SCAN_ROWS {
        return Ok(None);
    }

    let cols = super::queries::query_cols(handle)?;
    let mut cells: Vec<(u16, u32)> = Vec::new();
    let mut chars: Vec<Option<char>> = Vec::new();
    for row in start.y..=end.y {
        let first_col = if row == start.y { start.x } else { 0 };
        let last_col = if row == end.y {
            end.x
        } else {
            cols.saturating_sub(1)
        };
        for col in first_col..=last_col {
            let text = screen_cell_text(handle, col, row)?;
            // A wide glyph's spacer reads as "" and a blank cell as " ": neither has a character.
            chars.push(text.chars().find(|ch| !ch.is_whitespace()));
            cells.push((col, row));
        }
    }
    let Some(pressed_index) = cells
        .iter()
        .position(|&(col, row)| col == pressed.x && row == pressed.y)
    else {
        return Ok(None);
    };
    let (run_start, run_end) = word_span(&chars, pressed_index);
    if run_start == 0 && run_end == cells.len() {
        return Ok(None);
    }
    let (start_col, start_row) = cells[run_start];
    let (end_col, end_row) = cells[run_end - 1];
    Ok(Some(GhosttySelection {
        size: std::mem::size_of::<GhosttySelection>(),
        start: screen_ref(handle, start_col, start_row)?,
        end: screen_ref(handle, end_col, end_row)?,
        rectangle: false,
    }))
}

/// Selection a double click on `grid_ref` makes, or `None` on an unwritten cell.
fn double_click_selection_at(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: GhosttyGridRef,
) -> Result<Option<GhosttySelection>, NativeTerminalError> {
    if let Some(url) = url_selection_at(handle, grid_ref)? {
        return Ok(Some(url));
    }
    let word = match word_selection(handle, grid_ref) {
        Err(NativeTerminalError::NoValue) => return Ok(None),
        word => word?,
    };
    Ok(Some(
        narrowed_word_selection(handle, grid_ref, &word)?.unwrap_or(word),
    ))
}

/// Apply the double-click rules to both ends of a word drag. Ghostty recomputes plain
/// words on every motion event, even within the pressed cell, which would undo them.
fn double_click_drag_selection(
    gesture: &SelectionGestureGuard,
    handle: NonNull<GhosttyTerminalImpl>,
    drag_ref: GhosttyGridRef,
    dragged: &GhosttySelection,
) -> Result<GhosttySelection, NativeTerminalError> {
    let mut anchor_ref = GhosttyGridRef::default();
    // SAFETY: Category: Foreign Data Extraction.
    // Invariant: both handles are live; out pointer is writable storage of the documented GhosttyGridRef type.
    let result = unsafe {
        ghostty_selection_gesture_get(
            gesture.as_ptr(),
            handle.as_ptr(),
            GHOSTTY_SELECTION_GESTURE_DATA_ANCHOR,
            &mut anchor_ref as *mut GhosttyGridRef as *mut c_void,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_selection_gesture_get(Anchor)")?;

    let anchor = screen_point(
        handle,
        &anchor_ref,
        "ghostty_terminal_point_from_grid_ref(DragAnchor)",
    )?;
    let drag = screen_point(
        handle,
        &drag_ref,
        "ghostty_terminal_point_from_grid_ref(DragCurrent)",
    )?;
    let (first, last) = if (drag.y, drag.x) < (anchor.y, anchor.x) {
        (drag_ref, anchor_ref)
    } else {
        (anchor_ref, drag_ref)
    };
    // An end on an unwritten cell keeps the nearest word Ghostty picked for it.
    let mut selection = *dragged;
    if let Some(word) = double_click_selection_at(handle, first)? {
        selection.start = word.start;
    }
    if let Some(word) = double_click_selection_at(handle, last)? {
        selection.end = word.end;
    }
    Ok(selection)
}

/// Current click count of an active gesture (0 when inactive).
fn gesture_click_count(
    gesture: &SelectionGestureGuard,
    terminal: NonNull<GhosttyTerminalImpl>,
) -> Result<u8, NativeTerminalError> {
    let mut count: u8 = 0;
    // SAFETY: Category: Foreign Data Extraction.
    // Invariant: both handles are live; out pointer is writable stack storage of the documented u8 type.
    let result = unsafe {
        ghostty_selection_gesture_get(
            gesture.as_ptr(),
            terminal.as_ptr(),
            GHOSTTY_SELECTION_GESTURE_DATA_CLICK_COUNT,
            &mut count as *mut u8 as *mut c_void,
        )
    };
    if result == GHOSTTY_NO_VALUE {
        return Ok(0);
    }
    NativeTerminalError::from_c_result(result, "ghostty_selection_gesture_get(ClickCount)")?;
    Ok(count)
}

/// Read one physical viewport row without altering the active selection.
pub fn line_text_at(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u16,
) -> Result<String, NativeTerminalError> {
    let start = viewport_ref(handle, 0, row)?;
    let _ = viewport_ref(handle, col, row)?;
    let cols = super::queries::query_cols(handle)?;
    let end = viewport_ref(handle, cols - 1, row)?;
    let selection = GhosttySelection {
        size: std::mem::size_of::<GhosttySelection>(),
        start,
        end,
        rectangle: true,
    };
    Ok(format_selection(handle, Some(&selection), false)?.unwrap_or_default())
}

/// Soft-wrap state of one physical viewport row, as the terminal recorded it while printing:
/// `(wraps into the next row, continues the previous row)`. An explicit newline never sets
/// either flag, even when the row is exactly full.
pub fn line_wrap_at(
    handle: NonNull<GhosttyTerminalImpl>,
    row: u16,
) -> Result<(bool, bool), NativeTerminalError> {
    let raw_row = grid_row(&viewport_ref(handle, 0, row)?)?;
    Ok((
        row_flag(raw_row, GHOSTTY_ROW_DATA_WRAP, "ghostty_row_get(Wrap)")?,
        row_flag(
            raw_row,
            GHOSTTY_ROW_DATA_WRAP_CONTINUATION,
            "ghostty_row_get(WrapContinuation)",
        )?,
    ))
}

/// Whether the terminal soft-wrapped a screen row into the next one.
pub(super) fn screen_row_wraps(
    handle: NonNull<GhosttyTerminalImpl>,
    row: u32,
) -> Result<bool, NativeTerminalError> {
    let raw_row = grid_row(&screen_ref(handle, 0, row)?)?;
    row_flag(raw_row, GHOSTTY_ROW_DATA_WRAP, "ghostty_row_get(Wrap)")
}

/// Whether a screen row continues on the next one and its last column holds a glyph or the gap a
/// wide one left, so that writing its text again wraps it again.
pub(super) fn screen_row_fills_and_wraps(
    handle: NonNull<GhosttyTerminalImpl>,
    row: u32,
    last_col: u16,
) -> Result<bool, NativeTerminalError> {
    Ok(screen_row_wraps(handle, row)? && screen_cell_text(handle, last_col, row)? != " ")
}

fn grid_row(grid_ref: &GhosttyGridRef) -> Result<GhosttyRow, NativeTerminalError> {
    let mut raw_row: GhosttyRow = 0;
    // SAFETY: Category: Foreign Row Extraction.
    // Invariant: grid_ref was just produced by a live terminal; out_row is writable stack storage.
    let result = unsafe { ghostty_grid_ref_row(grid_ref, &mut raw_row) };
    NativeTerminalError::from_c_result(result, "ghostty_grid_ref_row")?;
    Ok(raw_row)
}

fn row_flag(
    row: GhosttyRow,
    data: c_int,
    context: &'static str,
) -> Result<bool, NativeTerminalError> {
    let mut value: u8 = 0;
    // SAFETY: Category: Foreign Row Data Extraction.
    // Invariant: row is passed by value; both requested kinds are documented to write one C bool.
    let result = unsafe { ghostty_row_get(row, data, &mut value as *mut u8 as *mut c_void) };
    NativeTerminalError::from_c_result(result, context)?;
    NativeTerminalError::decode_c_bool(value, context)
}

/// Returns the OSC 8 hyperlink URI associated with the cell at (col, row) in viewport coordinates, if any.
pub fn hyperlink_uri_at(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u16,
) -> Result<Option<String>, NativeTerminalError> {
    let grid_ref = viewport_ref(handle, col, row)?;
    let mut buf = vec![0u8; 2048];
    let mut out_len: usize = 0;

    // SAFETY: Category: Foreign Hyperlink Query.
    // Invariant: grid_ref was produced by this terminal and is valid; buf points to writable heap storage of 2048 bytes; out_len is valid writable stack storage.
    let mut result = unsafe {
        ghostty_grid_ref_hyperlink_uri(&grid_ref, buf.as_mut_ptr(), buf.len(), &mut out_len)
    };

    if (result == GHOSTTY_OUT_OF_SPACE || out_len > buf.len()) && out_len > 0 {
        let retry_len = out_len.min(65536);
        buf.resize(retry_len, 0);
        // SAFETY: Category: Foreign Hyperlink Query Retry.
        // Invariant: grid_ref is unchanged and valid; buf is resized to retry_len bytes; out_len is valid writable stack storage.
        result = unsafe {
            ghostty_grid_ref_hyperlink_uri(&grid_ref, buf.as_mut_ptr(), buf.len(), &mut out_len)
        };
    }

    NativeTerminalError::from_c_result(result, "ghostty_grid_ref_hyperlink_uri")?;

    if out_len == 0 {
        return Ok(None);
    }

    let actual_len = out_len.min(buf.len());
    buf.truncate(actual_len);
    Ok(String::from_utf8(buf).ok())
}

pub fn clear_selection(handle: NonNull<GhosttyTerminalImpl>) -> Result<(), NativeTerminalError> {
    // SAFETY: Category: Foreign Selection Mutation.
    // Invariant: null value is the documented way to clear the active selection.
    let result = unsafe {
        ghostty_terminal_set(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_OPT_SELECTION,
            std::ptr::null(),
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_set(ClearSelection)")
}

/// Whether the terminal currently holds any active selection, regardless of whether it is
/// currently scrolled inside the visible viewport.
pub fn has_selection(handle: NonNull<GhosttyTerminalImpl>) -> Result<bool, NativeTerminalError> {
    let mut selection = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Query.
    // Invariant: output points to initialized writable GhosttySelection stack storage.
    let result = unsafe {
        ghostty_terminal_get(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_DATA_SELECTION,
            &mut selection as *mut GhosttySelection as *mut c_void,
        )
    };
    if result == GHOSTTY_NO_VALUE {
        return Ok(false);
    }
    NativeTerminalError::from_c_result(result, "ghostty_terminal_get(Selection)")?;
    Ok(true)
}

pub fn selection_range(
    handle: NonNull<GhosttyTerminalImpl>,
) -> Result<Option<(u16, u16, u16, u16)>, NativeTerminalError> {
    let mut selection = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Extraction.
    // Invariant: output points to initialized writable GhosttySelection stack storage.
    let result = unsafe {
        ghostty_terminal_get(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_DATA_SELECTION,
            &mut selection as *mut GhosttySelection as *mut c_void,
        )
    };
    if result == GHOSTTY_NO_VALUE {
        return Ok(None);
    }
    NativeTerminalError::from_c_result(result, "ghostty_terminal_get(Selection)")?;

    let mut ordered = GhosttySelection::default();
    // SAFETY: Category: Foreign Selection Ordering.
    // Invariant: selection is a fresh snapshot from this terminal and no mutation has occurred.
    let result = unsafe {
        ghostty_terminal_selection_ordered(
            handle.as_ptr(),
            &selection,
            GHOSTTY_SELECTION_ORDER_FORWARD,
            &mut ordered,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_selection_ordered")?;

    let mut start = GhosttyPointCoordinate::default();
    let mut end = GhosttyPointCoordinate::default();
    // SAFETY: Category: Foreign Grid Coordinate Conversion.
    // Invariant: ordered endpoints are fresh refs from this terminal; outputs are writable stack storage.
    let start_result = unsafe {
        ghostty_terminal_point_from_grid_ref(
            handle.as_ptr(),
            &ordered.start,
            GHOSTTY_POINT_TAG_SCREEN,
            &mut start,
        )
    };
    NativeTerminalError::from_c_result(
        start_result,
        "ghostty_terminal_point_from_grid_ref(Start)",
    )?;
    // SAFETY: Category: Foreign Grid Coordinate Conversion.
    // Invariant: ordered endpoints are fresh refs from this terminal; outputs are writable stack storage.
    let end_result = unsafe {
        ghostty_terminal_point_from_grid_ref(
            handle.as_ptr(),
            &ordered.end,
            GHOSTTY_POINT_TAG_SCREEN,
            &mut end,
        )
    };
    NativeTerminalError::from_c_result(end_result, "ghostty_terminal_point_from_grid_ref(End)")?;

    let sb = super::viewport::query_scrollbar(handle)?;
    let offset = sb.offset;
    let v_rows = sb.len;
    let start_y = start.y as u64;
    let end_y = end.y as u64;

    let (min_y, max_y, min_x, max_x) = if (start_y, start.x) <= (end_y, end.x) {
        (start_y, end_y, start.x, end.x)
    } else {
        (end_y, start_y, end.x, start.x)
    };

    if max_y < offset || min_y >= offset + v_rows {
        return Ok(None);
    }

    let cols = super::queries::query_cols(handle)?;
    let rows = super::queries::query_rows(handle)?;

    let (v_start_col, v_start_row) = if min_y < offset {
        (0, 0)
    } else {
        (min_x, (min_y - offset) as u16)
    };

    let (v_end_col, v_end_row) = if max_y >= offset + v_rows {
        (cols.saturating_sub(1), rows.saturating_sub(1))
    } else {
        (max_x, (max_y - offset) as u16)
    };

    Ok(Some((v_start_col, v_start_row, v_end_col, v_end_row)))
}

pub fn create_selection_gesture() -> Result<SelectionGestureGuard, NativeTerminalError> {
    let mut gesture: GhosttySelectionGesture = std::ptr::null_mut();
    // SAFETY: Category: Foreign Handle Allocation. Null allocator selects default.
    let result = unsafe { ghostty_selection_gesture_new(std::ptr::null(), &mut gesture) };
    NativeTerminalError::from_c_result(result, "ghostty_selection_gesture_new")?;
    let non_null = NonNull::new(gesture).ok_or_else(|| {
        NativeTerminalError::InvalidValue(
            "ghostty_selection_gesture_new returned null pointer".to_string(),
        )
    })?;
    Ok(SelectionGestureGuard::new(non_null))
}

pub fn reset_selection_gesture(
    gesture: &SelectionGestureGuard,
    terminal: NonNull<GhosttyTerminalImpl>,
) {
    // SAFETY: Category: Foreign State Mutation. Both handles are valid.
    unsafe {
        ghostty_selection_gesture_reset(gesture.as_ptr(), terminal.as_ptr());
    }
}

pub fn apply_mouse_gesture(
    terminal: NonNull<GhosttyTerminalImpl>,
    gesture: &SelectionGestureGuard,
    event: &MouseEvent,
) -> Result<(), NativeTerminalError> {
    if !event.position.x.is_finite() || !event.position.y.is_finite() {
        return Err(NativeTerminalError::InvalidValue(
            "MousePosition x and y coordinates must be finite".to_string(),
        ));
    }

    // Non-left buttons (right-click context menu, middle-click) never start, extend, or clear a
    // left-button selection gesture.
    if event.button.is_some() && event.button != Some(MouseButton::Left) {
        return Ok(());
    }

    let cols = super::queries::query_cols(terminal)?;
    let rows = super::queries::query_rows(terminal)?;

    let sz = event.size.ok_or_else(|| {
        NativeTerminalError::InvalidValue(
            "mouse gesture requires authoritative renderer size".to_string(),
        )
    })?;
    let (cell_width, cell_height, padding_left, padding_top, screen_height) = (
        sz.cell_width.max(1),
        sz.cell_height.max(1),
        sz.padding_left,
        sz.padding_top,
        sz.screen_height.max(1),
    );

    let rel_x = (event.position.x.max(0.0) - padding_left as f32).max(0.0);
    let rel_y = (event.position.y.max(0.0) - padding_top as f32).max(0.0);
    let col = ((rel_x / cell_width as f32) as u16).min(cols.saturating_sub(1));
    let row = ((rel_y / cell_height as f32) as u16).min(rows.saturating_sub(1));

    let grid_ref = viewport_ref(terminal, col, row)?;

    match event.action {
        MouseAction::Press => {
            let mut event_raw: GhosttySelectionGestureEvent = std::ptr::null_mut();
            // SAFETY: Category: Foreign Resource Allocation. Creates selection gesture event.
            let res = unsafe {
                ghostty_selection_gesture_event_new(
                    std::ptr::null(),
                    &mut event_raw,
                    GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_PRESS,
                )
            };
            NativeTerminalError::from_c_result(res, "ghostty_selection_gesture_event_new(Press)")?;
            let non_null = NonNull::new(event_raw).ok_or_else(|| {
                NativeTerminalError::InvalidValue(
                    "ghostty_selection_gesture_event_new returned null pointer".to_string(),
                )
            })?;
            let event_guard = SelectionGestureEventGuard(non_null);

            // SAFETY: Category: Foreign Option Configuration. grid_ref is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF,
                    &grid_ref as *const GhosttyGridRef as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(res, "ghostty_selection_gesture_event_set(Ref)")?;

            let pos = GhosttySurfacePosition {
                x: event.position.x as f64,
                y: event.position.y as f64,
            };
            // SAFETY: Category: Foreign Option Configuration. pos is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_POSITION,
                    &pos as *const GhosttySurfacePosition as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(
                res,
                "ghostty_selection_gesture_event_set(Position)",
            )?;

            // Maximum repeat-click distance in surface pixels. Set comfortably to 2 cell widths or min 16px.
            let repeat_distance: f64 = (cell_width as f64 * 2.0).max(16.0);
            // SAFETY: Category: Foreign Option Configuration. repeat_distance is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REPEAT_DISTANCE,
                    &repeat_distance as *const f64 as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(
                res,
                "ghostty_selection_gesture_event_set(RepeatDistance)",
            )?;

            // Maximum interval between repeat clicks in nanoseconds: 500ms default.
            let repeat_interval_ns: u64 = 500_000_000;
            // SAFETY: Category: Foreign Option Configuration. repeat_interval_ns is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REPEAT_INTERVAL_NS,
                    &repeat_interval_ns as *const u64 as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(
                res,
                "ghostty_selection_gesture_event_set(RepeatIntervalNs)",
            )?;

            // Monotonic event time in nanoseconds. Uses wire timestamp if provided or falls back to system monotonic clock.
            let time_ns: u64 = event.timestamp_ns.unwrap_or_else(|| {
                use std::sync::LazyLock;
                use std::time::Instant;
                static START: LazyLock<Instant> = LazyLock::new(Instant::now);
                START.elapsed().as_nanos() as u64
            });
            // SAFETY: Category: Foreign Option Configuration. time_ns is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_TIME_NS,
                    &time_ns as *const u64 as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(res, "ghostty_selection_gesture_event_set(TimeNs)")?;

            let mut selection = GhosttySelection::default();
            // SAFETY: Category: Foreign Selection Gesture Event Application.
            // Invariant: gesture and terminal are live handles; selection is stack allocated.
            let event_res = unsafe {
                ghostty_selection_gesture_event(
                    gesture.as_ptr(),
                    terminal.as_ptr(),
                    event_guard.0.as_ptr(),
                    &mut selection,
                )
            };
            if event_res == GHOSTTY_SUCCESS {
                // The gesture owns single/double/triple-click behavior. Double click on a
                // URL must select the whole URL rather than the word fragment Ghostty's
                // word boundaries produce (`:` and `/` split `https://host/path`), and
                // a plain word stops where Latin text meets Hangul/CJK.
                let widened = if gesture_click_count(gesture, terminal)? == 2 {
                    match url_selection_at(terminal, grid_ref)? {
                        Some(url) => Some(url),
                        None => narrowed_word_selection(terminal, grid_ref, &selection)?,
                    }
                } else {
                    None
                };
                install_selection(terminal, widened.as_ref().unwrap_or(&selection))?;
            } else if event_res == GHOSTTY_NO_VALUE {
                clear_selection(terminal)?;
            } else {
                NativeTerminalError::from_c_result(
                    event_res,
                    "ghostty_selection_gesture_event(Press)",
                )?;
            }
        }
        MouseAction::Motion => {
            let mut event_raw: GhosttySelectionGestureEvent = std::ptr::null_mut();
            // SAFETY: Category: Foreign Resource Allocation. Creates selection gesture event.
            let res = unsafe {
                ghostty_selection_gesture_event_new(
                    std::ptr::null(),
                    &mut event_raw,
                    GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_DRAG,
                )
            };
            NativeTerminalError::from_c_result(res, "ghostty_selection_gesture_event_new(Drag)")?;
            let non_null = NonNull::new(event_raw).ok_or_else(|| {
                NativeTerminalError::InvalidValue(
                    "ghostty_selection_gesture_event_new returned null pointer".to_string(),
                )
            })?;
            let event_guard = SelectionGestureEventGuard(non_null);

            // SAFETY: Category: Foreign Option Configuration. grid_ref is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF,
                    &grid_ref as *const GhosttyGridRef as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(res, "ghostty_selection_gesture_event_set(Ref)")?;

            let pos = GhosttySurfacePosition {
                x: event.position.x as f64,
                y: event.position.y as f64,
            };
            // SAFETY: Category: Foreign Option Configuration. pos is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_POSITION,
                    &pos as *const GhosttySurfacePosition as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(
                res,
                "ghostty_selection_gesture_event_set(Position)",
            )?;

            let geometry = GhosttySelectionGestureGeometry {
                columns: u32::from(cols).max(1),
                cell_width,
                padding_left,
                screen_height,
            };
            // SAFETY: Category: Foreign Option Configuration. geometry is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_GEOMETRY,
                    &geometry as *const GhosttySelectionGestureGeometry as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(
                res,
                "ghostty_selection_gesture_event_set(Geometry)",
            )?;

            let mut selection = GhosttySelection::default();
            // SAFETY: Category: Foreign Selection Gesture Event Application.
            // Invariant: gesture and terminal are live handles; selection is stack allocated.
            let event_res = unsafe {
                ghostty_selection_gesture_event(
                    gesture.as_ptr(),
                    terminal.as_ptr(),
                    event_guard.0.as_ptr(),
                    &mut selection,
                )
            };
            if event_res == GHOSTTY_SUCCESS {
                if gesture_click_count(gesture, terminal)? == 2 {
                    selection =
                        double_click_drag_selection(gesture, terminal, grid_ref, &selection)?;
                }
                install_selection(terminal, &selection)?;
            } else if event_res != GHOSTTY_NO_VALUE {
                NativeTerminalError::from_c_result(
                    event_res,
                    "ghostty_selection_gesture_event(Drag)",
                )?;
            }
        }
        MouseAction::Release => {
            let mut event_raw: GhosttySelectionGestureEvent = std::ptr::null_mut();
            // SAFETY: Category: Foreign Resource Allocation. Creates selection gesture event.
            let res = unsafe {
                ghostty_selection_gesture_event_new(
                    std::ptr::null(),
                    &mut event_raw,
                    GHOSTTY_SELECTION_GESTURE_EVENT_TYPE_RELEASE,
                )
            };
            NativeTerminalError::from_c_result(
                res,
                "ghostty_selection_gesture_event_new(Release)",
            )?;
            let non_null = NonNull::new(event_raw).ok_or_else(|| {
                NativeTerminalError::InvalidValue(
                    "ghostty_selection_gesture_event_new returned null pointer".to_string(),
                )
            })?;
            let event_guard = SelectionGestureEventGuard(non_null);

            // SAFETY: Category: Foreign Option Configuration. grid_ref is valid stack storage.
            let res = unsafe {
                ghostty_selection_gesture_event_set(
                    event_guard.0.as_ptr(),
                    GHOSTTY_SELECTION_GESTURE_EVENT_OPT_REF,
                    &grid_ref as *const GhosttyGridRef as *const c_void,
                )
            };
            NativeTerminalError::from_c_result(res, "ghostty_selection_gesture_event_set(Ref)")?;

            // SAFETY: Category: Foreign Selection Gesture Event Application.
            // Invariant: Release event takes NULL out_selection and returns GHOSTTY_NO_VALUE.
            let event_res = unsafe {
                ghostty_selection_gesture_event(
                    gesture.as_ptr(),
                    terminal.as_ptr(),
                    event_guard.0.as_ptr(),
                    std::ptr::null_mut(),
                )
            };
            if event_res != GHOSTTY_SUCCESS && event_res != GHOSTTY_NO_VALUE {
                NativeTerminalError::from_c_result(
                    event_res,
                    "ghostty_selection_gesture_event(Release)",
                )?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::TerminalEngine;
    use crate::{MousePosition, NativeTerminal};

    #[test]
    fn mouse_gesture_without_authoritative_renderer_size_is_rejected() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        let event = MouseEvent {
            action: MouseAction::Press,
            button: Some(MouseButton::Left),
            position: MousePosition { x: 10.0, y: 10.0 },
            modifiers: Default::default(),
            size: None,
            timestamp_ns: None,
        };

        let error = terminal
            .handle_mouse_gesture(&event)
            .expect_err("missing authoritative renderer size must fail");

        assert_eq!(
            error,
            NativeTerminalError::InvalidValue(
                "mouse gesture requires authoritative renderer size".to_string()
            )
        );
    }

    #[test]
    fn non_left_mouse_gestures_preserve_existing_selection() {
        let mut terminal = NativeTerminal::new(80, 24).expect("create native terminal");
        terminal.feed(b"hello world").expect("feed text");
        terminal.select_all().expect("select all");
        assert!(terminal.has_selection().expect("has selection"));
        let before = terminal.selection_text().expect("selection text");
        assert!(before.as_deref().is_some_and(|s| s.contains("hello world")));

        for button in [MouseButton::Right, MouseButton::Middle] {
            for action in [
                MouseAction::Press,
                MouseAction::Motion,
                MouseAction::Release,
            ] {
                let event = MouseEvent {
                    action,
                    button: Some(button),
                    position: MousePosition { x: 12.0, y: 12.0 },
                    modifiers: Default::default(),
                    size: None,
                    timestamp_ns: None,
                };
                terminal
                    .handle_mouse_gesture(&event)
                    .expect("non-left gesture must be ignored without clearing selection");
            }
        }
        assert!(terminal.has_selection().expect("selection stays active"));
        assert_eq!(terminal.selection_text().expect("selection text"), before);
    }
}
