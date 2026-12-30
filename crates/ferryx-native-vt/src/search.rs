//! Scrollback-aware terminal grid text search.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

#[path = "search_matching.rs"]
mod matching;

use super::error::NativeTerminalError;
use super::queries::query_cols;
use super::selection::screen_row_wraps;
use super::snapshot::CellWide;
use super::sys::ffi::{
    ghostty_cell_get, ghostty_grid_ref_cell, ghostty_grid_ref_graphemes, ghostty_terminal_grid_ref,
    ghostty_terminal_point_from_grid_ref,
};
use super::sys::search::{
    ghostty_search_free, ghostty_search_get, ghostty_search_new, ghostty_search_run,
    ghostty_search_set, GhosttySearch, GhosttySearchImpl, GhosttySelectionBuffer,
};
use super::sys::types::{
    GhosttyCell, GhosttyGridRef, GhosttyPoint, GhosttyPointCoordinate, GhosttyPointValue,
    GhosttySelection, GhosttyString, GhosttyTerminalImpl, GHOSTTY_CELL_DATA_WIDE,
    GHOSTTY_POINT_TAG_SCREEN, GHOSTTY_SEARCH_DATA_MATCHES, GHOSTTY_SEARCH_OPT_NEEDLE,
};

/// Whether a cell holds a narrow or wide glyph, or is one of the cells a wide glyph leaves
/// without text: the one after it (tail), and the last column of a row whose next glyph did
/// not fit and wrapped (head).
pub fn cell_wide(grid_ref: &GhosttyGridRef) -> Result<CellWide, NativeTerminalError> {
    let mut cell: GhosttyCell = 0;
    // SAFETY: Category: Foreign Cell Extraction.
    // Invariant: grid_ref is fresh and valid until the next mutation; cell is writable stack storage.
    let result = unsafe { ghostty_grid_ref_cell(grid_ref, &mut cell) };
    NativeTerminalError::from_c_result(result, "ghostty_grid_ref_cell")?;
    let mut wide: c_int = 0;
    // SAFETY: Category: Foreign Cell Data Extraction.
    // Invariant: cell is passed by value; wide is writable stack storage of the documented c_int type.
    let result = unsafe {
        ghostty_cell_get(
            cell,
            GHOSTTY_CELL_DATA_WIDE,
            &mut wide as *mut c_int as *mut c_void,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_cell_get(Wide)")?;
    CellWide::try_from(wide)
}

fn read_cell_text_and_wide(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u32,
) -> Result<(String, CellWide), NativeTerminalError> {
    let point = GhosttyPoint {
        tag: GHOSTTY_POINT_TAG_SCREEN,
        value: GhosttyPointValue {
            coordinate: GhosttyPointCoordinate { x: col, y: row },
        },
    };
    let mut grid_ref = GhosttyGridRef::default();
    // SAFETY: Category: Foreign Grid Reference Extraction.
    // Invariant: handle is live; screen point is caller-bounded; output is writable stack storage.
    let result = unsafe { ghostty_terminal_grid_ref(handle.as_ptr(), point, &mut grid_ref) };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_grid_ref(Search)")?;

    // Fast path: try an 8-codepoint stack buffer in a single FFI call before falling back to heap.
    let mut stack_buf = [0u32; 8];
    let mut written = 0usize;
    // SAFETY: Category: Foreign Buffer Extraction.
    // Invariant: grid_ref is fresh and valid until the next mutation; stack_buf has 8 elements.
    let query = unsafe {
        ghostty_grid_ref_graphemes(
            &grid_ref,
            stack_buf.as_mut_ptr(),
            stack_buf.len(),
            &mut written,
        )
    };
    let mut heap_buf: Vec<u32>;
    let codepoints: &[u32] =
        match NativeTerminalError::from_c_result(query, "ghostty_grid_ref_graphemes") {
            Ok(()) => &stack_buf[..written],
            Err(NativeTerminalError::OutOfSpace) => {
                heap_buf = vec![0u32; written];
                let mut heap_written = 0usize;
                // SAFETY: Category: Foreign Buffer Extraction.
                // Invariant: grid_ref remains fresh and heap_buf is writable for its declared length.
                let result = unsafe {
                    ghostty_grid_ref_graphemes(
                        &grid_ref,
                        heap_buf.as_mut_ptr(),
                        heap_buf.len(),
                        &mut heap_written,
                    )
                };
                NativeTerminalError::from_c_result(result, "ghostty_grid_ref_graphemes(heap)")?;
                heap_buf.truncate(heap_written);
                heap_buf.as_slice()
            }
            Err(err) => return Err(err),
        };

    if codepoints.is_empty() {
        let wide = cell_wide(&grid_ref)?;
        if matches!(wide, CellWide::SpacerTail | CellWide::SpacerHead) {
            return Ok((String::new(), wide));
        }
        return Ok((" ".to_string(), wide));
    }

    let mut text = String::with_capacity(codepoints.len());
    for &codepoint in codepoints {
        let ch = char::from_u32(codepoint).ok_or_else(|| {
            NativeTerminalError::InvalidValue(format!(
                "invalid Unicode scalar returned for grid cell: {codepoint:#x}"
            ))
        })?;
        text.push(ch);
    }
    Ok((text, CellWide::Narrow))
}

/// Read the grapheme cluster rendered by a single screen-coordinate cell.
/// Blank cells read as a single space so a row reads as contiguous text; a wide glyph's
/// spacer reads as an empty string, because it is part of the glyph.
pub fn screen_cell_text(
    handle: NonNull<GhosttyTerminalImpl>,
    col: u16,
    row: u32,
) -> Result<String, NativeTerminalError> {
    Ok(read_cell_text_and_wide(handle, col, row)?.0)
}

/// Find every match as `(screen row, first column, last column)`, both columns inclusive and
/// covering both cells of a wide glyph.
///
/// Rows joined by a soft wrap are searched as one line. A match that continues on the next row
/// is reported on the row it starts on and ends at the last glyph of that row.
pub fn search_grid(
    handle: NonNull<GhosttyTerminalImpl>,
    cols: u16,
    total_rows: usize,
    query: &str,
    case_sensitive: bool,
) -> Result<Vec<(u16, u16, u16)>, NativeTerminalError> {
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let normalized_query = if case_sensitive {
        query.to_owned()
    } else {
        query.to_lowercase()
    };

    let row_count = total_rows.min(usize::from(u16::MAX) + 1);
    let mut matches = Vec::new();
    // Glyphs not yet searched from, and the `(row, first column, last column)` each one covers.
    let mut cells = Vec::with_capacity(cols as usize);
    let mut spans: Vec<(u16, u16, u16)> = Vec::with_capacity(cols as usize);
    for row in 0..row_count {
        for col in 0..cols {
            let (text, wide) = read_cell_text_and_wide(handle, col, row as u32)?;
            if text.is_empty() {
                // A spacer is no glyph of its own: a tail widens the glyph before it, and a
                // head only fills the row before a wide glyph that wrapped.
                if wide == CellWide::SpacerTail {
                    if let Some(span) = spans.last_mut() {
                        span.2 = col;
                    }
                }
                continue;
            }
            cells.push(text);
            spans.push((row as u16, col, col));
        }

        let starts = if row + 1 < row_count && screen_row_wraps(handle, row as u32)? {
            // Every cell holds at least one byte, so a match never needs more cells than the
            // query has bytes. Starts that may need the next row wait for it.
            (cells.len() + 1).saturating_sub(normalized_query.len())
        } else {
            cells.len()
        };
        let report_match = |start: usize, end: usize| {
            let (row, first, _) = spans[start];
            let on_row = spans[start..=end].partition_point(|span| span.0 == row);
            matches.push((row, first, spans[start + on_row - 1].2));
        };
        matching::for_each_match(
            &cells,
            starts,
            &normalized_query,
            case_sensitive,
            report_match,
        );
        cells.drain(..starts);
        spans.drain(..starts);
    }
    Ok(matches)
}

/// Whether `search_with_ghostty` returns exactly what `search_grid` returns for this query.
///
/// `ghostty_search` matches bytes of the plain-formatted screen and folds only ASCII letters,
/// with no case-sensitive mode (search.h). It is therefore only exact for case-insensitive
/// needles of printable ASCII that:
/// - do not start or end with a space (the formatter trims trailing blanks per row, while
///   `search_grid` reads every blank cell as a space), and
/// - contain no `k`/`K` (`search_grid` lowercases with Unicode rules, where U+212A KELVIN SIGN
///   becomes ASCII `k`; ghostty_search does not fold it).
///
/// Every other query must stay on `search_grid`.
pub fn ghostty_search_eligible(query: &str, case_sensitive: bool) -> bool {
    let bytes = query.as_bytes();
    !case_sensitive
        && bytes.first().is_some_and(u8::is_ascii_graphic)
        && bytes.last().is_some_and(u8::is_ascii_graphic)
        && bytes.iter().all(|&b| b == b' ' || b.is_ascii_graphic())
        && !bytes.iter().any(|b| b.eq_ignore_ascii_case(&b'k'))
}

/// Owns one `GhosttySearch` bound to a terminal and frees it on drop.
struct SearchHandle(NonNull<GhosttySearchImpl>);

impl SearchHandle {
    fn new(handle: NonNull<GhosttyTerminalImpl>) -> Result<Self, NativeTerminalError> {
        let mut raw: GhosttySearch = std::ptr::null_mut();
        // SAFETY: Category: Foreign Handle Creation.
        // Invariant: handle is a live terminal serialized by the caller's borrow; null allocator
        // selects the library default; raw is writable stack storage.
        let result = unsafe { ghostty_search_new(std::ptr::null(), &mut raw, handle.as_ptr()) };
        NativeTerminalError::from_c_result(result, "ghostty_search_new")?;
        NonNull::new(raw).map(Self).ok_or_else(|| {
            NativeTerminalError::InvalidValue("ghostty_search_new returned a null search".into())
        })
    }

    fn run(&self, needle: &str) -> Result<(), NativeTerminalError> {
        let needle = GhosttyString {
            ptr: needle.as_ptr(),
            len: needle.len(),
        };
        // SAFETY: Category: Foreign Option Write.
        // Invariant: the search is live; the needle bytes are copied by the library during the call.
        let result = unsafe {
            ghostty_search_set(
                self.0.as_ptr(),
                GHOSTTY_SEARCH_OPT_NEEDLE,
                (&needle as *const GhosttyString).cast(),
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_search_set(Needle)")?;
        // SAFETY: Category: Foreign Blocking Search.
        // Invariant: the search is live and the caller holds exclusive access to its terminal.
        let result = unsafe { ghostty_search_run(self.0.as_ptr()) };
        NativeTerminalError::from_c_result(result, "ghostty_search_run")
    }

    /// All matches on the active screen; valid until the terminal is next modified.
    fn matches(&self) -> Result<Vec<GhosttySelection>, NativeTerminalError> {
        let mut buffer = GhosttySelectionBuffer {
            ptr: std::ptr::null_mut(),
            cap: 0,
            len: 0,
        };
        // SAFETY: Category: Foreign Buffer Size Query.
        // Invariant: the search is live; a null ptr with cap 0 asks only for the required length.
        let result = unsafe {
            ghostty_search_get(
                self.0.as_ptr(),
                GHOSTTY_SEARCH_DATA_MATCHES,
                (&mut buffer as *mut GhosttySelectionBuffer).cast(),
            )
        };
        match NativeTerminalError::from_c_result(result, "ghostty_search_get(Matches size)") {
            Ok(()) => return Ok(Vec::new()),
            Err(NativeTerminalError::OutOfSpace) => {}
            Err(other) => return Err(other),
        }
        let mut selections = vec![GhosttySelection::default(); buffer.len];
        buffer = GhosttySelectionBuffer {
            ptr: selections.as_mut_ptr(),
            cap: selections.len(),
            len: 0,
        };
        // SAFETY: Category: Foreign Buffer Extraction.
        // Invariant: ptr addresses cap initialized, writable GhosttySelection entries.
        let result = unsafe {
            ghostty_search_get(
                self.0.as_ptr(),
                GHOSTTY_SEARCH_DATA_MATCHES,
                (&mut buffer as *mut GhosttySelectionBuffer).cast(),
            )
        };
        NativeTerminalError::from_c_result(result, "ghostty_search_get(Matches)")?;
        selections.truncate(buffer.len);
        Ok(selections)
    }
}

impl Drop for SearchHandle {
    fn drop(&mut self) {
        // SAFETY: Category: Foreign Handle Release.
        // Invariant: the search was created by ghostty_search_new and is freed exactly once here.
        unsafe { ghostty_search_free(self.0.as_ptr()) }
    }
}

fn match_screen_point(
    handle: NonNull<GhosttyTerminalImpl>,
    grid_ref: &GhosttyGridRef,
) -> Result<GhosttyPointCoordinate, NativeTerminalError> {
    let mut point = GhosttyPointCoordinate::default();
    // SAFETY: Category: Foreign Grid Coordinate Conversion.
    // Invariant: grid_ref is a match snapshot from this terminal, read before any mutation.
    let result = unsafe {
        ghostty_terminal_point_from_grid_ref(
            handle.as_ptr(),
            grid_ref,
            GHOSTTY_POINT_TAG_SCREEN,
            &mut point,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_point_from_grid_ref(Search)")?;
    Ok(point)
}

/// True when the cell holds exactly one codepoint. An ASCII needle can end on the base of a
/// grapheme that carries combining marks (`e` in `e\u{301}`); `search_grid` compares whole
/// cells, so such a match does not exist there.
fn holds_one_codepoint(grid_ref: &GhosttyGridRef) -> Result<bool, NativeTerminalError> {
    let mut codepoints = [0u32; 2];
    let mut written = 0usize;
    // SAFETY: Category: Foreign Buffer Extraction.
    // Invariant: grid_ref is a fresh match snapshot; codepoints is writable for its length.
    let result = unsafe {
        ghostty_grid_ref_graphemes(
            grid_ref,
            codepoints.as_mut_ptr(),
            codepoints.len(),
            &mut written,
        )
    };
    match NativeTerminalError::from_c_result(result, "ghostty_grid_ref_graphemes(SearchMatch)") {
        Ok(()) => Ok(written == 1),
        Err(NativeTerminalError::OutOfSpace) => Ok(false),
        Err(other) => Err(other),
    }
}

/// Search with libghostty-vt's `ghostty_search` and report matches the way `search_grid` does:
/// `(screen row, first column, last column)`, sorted, rows capped at `u16::MAX`. Rejects
/// any query for which `ghostty_search_eligible` is false.
pub fn search_with_ghostty(
    handle: NonNull<GhosttyTerminalImpl>,
    query: &str,
    case_sensitive: bool,
) -> Result<Vec<(u16, u16, u16)>, NativeTerminalError> {
    if !ghostty_search_eligible(query, case_sensitive) {
        return Err(NativeTerminalError::InvalidValue(format!(
            "query {query:?} (case_sensitive={case_sensitive}) must use search_grid"
        )));
    }
    let search = SearchHandle::new(handle)?;
    search.run(query)?;
    let selections = search.matches()?;
    let last_col = query_cols(handle)?.saturating_sub(1);
    let mut matches = Vec::with_capacity(selections.len());
    for selection in &selections {
        let start = match_screen_point(handle, &selection.start)?;
        let end = match_screen_point(handle, &selection.end)?;
        let (Ok(row), Ok(end_row)) = (u16::try_from(start.y), u16::try_from(end.y)) else {
            continue;
        };
        if !holds_one_codepoint(&selection.start)? || !holds_one_codepoint(&selection.end)? {
            continue;
        }
        // The needle is ASCII, so a match that wraps fills its first row to the last column.
        let end_col = if end_row == row { end.x } else { last_col };
        matches.push((row, start.x, end_col));
    }
    matches.sort_unstable();
    Ok(matches)
}
