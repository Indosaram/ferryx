//! Scrollback-aware terminal grid text search.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

use regex::{Regex, RegexBuilder};

#[path = "search_matching.rs"]
mod matching;

use super::error::NativeTerminalError;
use super::queries::query_cols;
use super::selection::screen_row_wraps;
use super::snapshot::CellWide;
use super::sys::constants::GHOSTTY_FORMATTER_FORMAT_PLAIN;
use super::sys::ffi::{
    ghostty_cell_get, ghostty_formatter_format_alloc, ghostty_formatter_free,
    ghostty_formatter_terminal_new, ghostty_free, ghostty_grid_ref_cell,
    ghostty_grid_ref_graphemes, ghostty_terminal_grid_ref, ghostty_terminal_point_from_grid_ref,
};
use super::sys::search::{
    ghostty_search_free, ghostty_search_get, ghostty_search_new, ghostty_search_run,
    ghostty_search_set, GhosttySearch, GhosttySearchImpl, GhosttySelectionBuffer,
};
use super::sys::types::{
    GhosttyCell, GhosttyFormatter, GhosttyFormatterScreenExtra, GhosttyFormatterTerminalExtra,
    GhosttyFormatterTerminalOptions, GhosttyGridRef, GhosttyPoint, GhosttyPointCoordinate,
    GhosttyPointValue, GhosttySelection, GhosttyString, GhosttyTerminalImpl,
    GHOSTTY_CELL_DATA_WIDE, GHOSTTY_POINT_TAG_SCREEN, GHOSTTY_SEARCH_DATA_MATCHES,
    GHOSTTY_SEARCH_OPT_NEEDLE,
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

    // Fast path: try a 16-codepoint stack buffer in a single FFI call before falling back to heap.
    let mut stack_buf = [0u32; 16];
    let mut written = 0usize;
    // SAFETY: Category: Foreign Buffer Extraction.
    // Invariant: grid_ref is fresh and valid until the next mutation; stack_buf has 16 elements.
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

/// Format the terminal screen as plain UTF-8 text in a single bulk FFI call.
fn format_plain_text(
    handle: NonNull<GhosttyTerminalImpl>,
    unwrap: bool,
) -> Result<Vec<u8>, NativeTerminalError> {
    let options = GhosttyFormatterTerminalOptions {
        size: std::mem::size_of::<GhosttyFormatterTerminalOptions>(),
        emit: GHOSTTY_FORMATTER_FORMAT_PLAIN,
        unwrap,
        trim: false,
        extra: GhosttyFormatterTerminalExtra {
            size: std::mem::size_of::<GhosttyFormatterTerminalExtra>(),
            palette: false,
            modes: false,
            scrolling_region: false,
            tabstops: false,
            pwd: false,
            keyboard: false,
            screen: GhosttyFormatterScreenExtra {
                size: std::mem::size_of::<GhosttyFormatterScreenExtra>(),
                cursor: false,
                style: false,
                hyperlink: false,
                protection: false,
                kitty_keyboard: false,
                charsets: false,
            },
        },
        selection: std::ptr::null(),
    };
    let mut formatter: GhosttyFormatter = std::ptr::null_mut();
    // SAFETY: Category: Foreign Handle Allocation.
    // Invariant: handle is a live terminal that outlives the formatter freed below; options is
    // fully initialized with matching struct sizes; out pointer is valid stack storage.
    let result = unsafe {
        ghostty_formatter_terminal_new(std::ptr::null(), &mut formatter, handle.as_ptr(), options)
    };
    NativeTerminalError::from_c_result(result, "ghostty_formatter_terminal_new(Search)")?;
    struct Guard(GhosttyFormatter);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: formatter was allocated by ghostty_formatter_terminal_new and is freed once.
            unsafe { ghostty_formatter_free(self.0) };
        }
    }
    let formatter = Guard(formatter);

    let mut ptr = std::ptr::null_mut();
    let mut len = 0usize;
    // SAFETY: Category: Foreign Allocated Buffer Extraction.
    // Invariant: formatter is live; null allocator selects default; outputs are stack storage.
    let result = unsafe {
        ghostty_formatter_format_alloc(formatter.0, std::ptr::null(), &mut ptr, &mut len)
    };
    NativeTerminalError::from_c_result(result, "ghostty_formatter_format_alloc(Search)")?;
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

fn contains_ascii_case_insensitive(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let last_start = haystack.len() - n;
    let mut i = 0;
    while i <= last_start {
        let b = haystack[i];
        if (b == first || b == first_upper) && haystack[i..i + n].eq_ignore_ascii_case(needle_lower)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Sound superset prefilter for bulk plain-text lines. Returning `false` guarantees
/// no cell-aligned match can exist in `line`; returning `true` routes the logical line
/// to exact cell-by-cell matching.
struct LinePrefilter {
    core: String,
    case_sensitive: bool,
    core_is_ascii: bool,
    fold_final_sigma: bool,
}

impl LinePrefilter {
    fn new(normalized_query: &str, case_sensitive: bool) -> Option<Self> {
        let trimmed = normalized_query.trim_matches(' ');
        if trimmed.is_empty() {
            return None;
        }
        let fold_final_sigma = !case_sensitive && trimmed.contains('ς');
        let core = if fold_final_sigma {
            trimmed.replace('ς', "σ")
        } else {
            trimmed.to_owned()
        };
        let core_is_ascii = core.is_ascii();
        Some(Self {
            core,
            case_sensitive,
            core_is_ascii,
            fold_final_sigma,
        })
    }

    fn could_match(&self, line: &str) -> bool {
        if line.is_empty() {
            return false;
        }
        if self.case_sensitive {
            return line.contains(self.core.as_str());
        }
        if self.core_is_ascii {
            if line.is_ascii() {
                return contains_ascii_case_insensitive(line.as_bytes(), self.core.as_bytes());
            }
            return line.to_lowercase().contains(self.core.as_str());
        }
        if line.is_ascii() {
            // ASCII characters never lowercase to non-ASCII characters.
            return false;
        }
        let lowered = line.to_lowercase();
        if self.fold_final_sigma {
            lowered.replace('ς', "σ").contains(self.core.as_str())
        } else {
            lowered.contains(self.core.as_str())
        }
    }
}

/// Append the glyphs of one screen row to `cells`, and the `(row, first column, last column)`
/// each one covers to `spans`.
fn read_row_glyphs(
    handle: NonNull<GhosttyTerminalImpl>,
    cols: u16,
    row: usize,
    cells: &mut Vec<String>,
    spans: &mut Vec<(u16, u16, u16)>,
) -> Result<(), NativeTerminalError> {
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
    Ok(())
}

/// The match over glyphs `start..=end`, cut to the row it starts on.
fn match_on_start_row(spans: &[(u16, u16, u16)], start: usize, end: usize) -> (u16, u16, u16) {
    let (row, first, _) = spans[start];
    let on_row = spans[start..=end].partition_point(|span| span.0 == row);
    (row, first, spans[start + on_row - 1].2)
}

pub(crate) fn search_grid_range(
    handle: NonNull<GhosttyTerminalImpl>,
    cols: u16,
    start_row: usize,
    end_row: usize,
    normalized_query: &str,
    case_sensitive: bool,
    matches: &mut Vec<(u16, u16, u16)>,
) -> Result<(), NativeTerminalError> {
    // Glyphs not yet searched from, and the `(row, first column, last column)` each one covers.
    let mut cells = Vec::with_capacity(cols as usize);
    let mut spans: Vec<(u16, u16, u16)> = Vec::with_capacity(cols as usize);
    for row in start_row..end_row {
        read_row_glyphs(handle, cols, row, &mut cells, &mut spans)?;

        let starts = if row + 1 < end_row && screen_row_wraps(handle, row as u32)? {
            // Every cell holds at least one byte, so a match never needs more cells than the
            // query has bytes. Starts that may need the next row wait for it.
            (cells.len() + 1).saturating_sub(normalized_query.len())
        } else {
            cells.len()
        };
        let report_match = |start: usize, end: usize| {
            matches.push(match_on_start_row(&spans, start, end));
        };
        matching::for_each_match(
            &cells,
            starts,
            normalized_query,
            case_sensitive,
            report_match,
        );
        cells.drain(..starts);
        spans.drain(..starts);
    }
    Ok(())
}

/// Match `regex` against each logical line (rows joined by soft wraps) of `start_row..end_row`.
/// Trailing blanks are no part of the line, so `$` matches after its last glyph.
fn search_regex_range(
    handle: NonNull<GhosttyTerminalImpl>,
    cols: u16,
    start_row: usize,
    end_row: usize,
    regex: &Regex,
    matches: &mut Vec<(u16, u16, u16)>,
) -> Result<(), NativeTerminalError> {
    let mut cells = Vec::with_capacity(cols as usize);
    let mut spans: Vec<(u16, u16, u16)> = Vec::with_capacity(cols as usize);
    for row in start_row..end_row {
        read_row_glyphs(handle, cols, row, &mut cells, &mut spans)?;
        if row + 1 < end_row && screen_row_wraps(handle, row as u32)? {
            continue;
        }
        let line = cells.concat();
        // Byte offset in `line` where each glyph ends.
        let ends: Vec<usize> = cells
            .iter()
            .scan(0, |end, cell| {
                *end += cell.len();
                Some(*end)
            })
            .collect();
        for found in regex.find_iter(line.trim_end_matches(' ')) {
            // `x*` also matches between glyphs, where there is nothing to show.
            if found.is_empty() {
                continue;
            }
            let start = ends.partition_point(|end| *end <= found.start());
            let end = ends.partition_point(|end| *end < found.end());
            matches.push(match_on_start_row(&spans, start, end));
        }
        cells.clear();
        spans.clear();
    }
    Ok(())
}

/// Screen row ranges of the logical lines that `line_could_match` accepts, read from the bulk
/// plain text. Empty without reading any line when `screen_could_match` refuses the whole text.
/// `None` when the text does not line up with the grid, so every row has to be searched.
fn candidate_line_ranges(
    handle: NonNull<GhosttyTerminalImpl>,
    total_rows: usize,
    row_count: usize,
    screen_could_match: impl Fn(&str) -> bool,
    line_could_match: impl Fn(&str) -> bool,
) -> Option<Vec<(usize, usize)>> {
    let unwrapped_bytes = format_plain_text(handle, true).ok()?;
    let wrapped_bytes = format_plain_text(handle, false).ok()?;
    let unwrapped_str = std::str::from_utf8(&unwrapped_bytes).ok()?;
    let wrapped_str = std::str::from_utf8(&wrapped_bytes).ok()?;
    let mut candidates = Vec::new();
    if unwrapped_str.is_empty() || !screen_could_match(unwrapped_str) {
        return Some(candidates);
    }
    let wrapped_lines: Vec<&str> = wrapped_str.split('\n').collect();
    if wrapped_lines.len() > total_rows {
        return None;
    }
    let mut row = 0usize;
    for logical in unwrapped_str.split('\n') {
        let start_row = row;
        let mut rest = logical;
        loop {
            rest = rest.strip_prefix(*wrapped_lines.get(row)?)?;
            row += 1;
            if rest.is_empty() {
                break;
            }
        }
        if start_row < row_count && line_could_match(logical) {
            candidates.push((start_row, row.min(row_count)));
        }
    }
    (row == wrapped_lines.len()).then_some(candidates)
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
    if query.is_empty() || cols == 0 || total_rows == 0 {
        return Ok(Vec::new());
    }

    let normalized_query = if case_sensitive {
        query.to_owned()
    } else {
        query.to_lowercase()
    };

    let row_count = total_rows.min(usize::from(u16::MAX) + 1);
    let mut matches = Vec::new();

    if let Some(prefilter) = LinePrefilter::new(&normalized_query, case_sensitive) {
        let could_match = |text: &str| prefilter.could_match(text);
        if let Some(ranges) =
            candidate_line_ranges(handle, total_rows, row_count, could_match, could_match)
        {
            for (start_row, end_row) in ranges {
                search_grid_range(
                    handle,
                    cols,
                    start_row,
                    end_row,
                    &normalized_query,
                    case_sensitive,
                    &mut matches,
                )?;
            }
            return Ok(matches);
        }
    }

    search_grid_range(
        handle,
        cols,
        0,
        row_count,
        &normalized_query,
        case_sensitive,
        &mut matches,
    )?;
    Ok(matches)
}

/// Find every non-empty match of a regular expression, reported the way [`search_grid`] reports
/// its matches. Rows joined by a soft wrap are one line; a match never spans two lines.
pub fn search_regex(
    handle: NonNull<GhosttyTerminalImpl>,
    cols: u16,
    total_rows: usize,
    pattern: &str,
    case_sensitive: bool,
) -> Result<Vec<(u16, u16, u16)>, NativeTerminalError> {
    let regex = RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .map_err(|error| NativeTerminalError::InvalidSearchPattern(error.to_string()))?;
    let mut matches = Vec::new();
    if pattern.is_empty() || cols == 0 || total_rows == 0 {
        return Ok(matches);
    }

    let row_count = total_rows.min(usize::from(u16::MAX) + 1);
    let ranges = candidate_line_ranges(
        handle,
        total_rows,
        row_count,
        |_| true,
        |line| regex.is_match(line.trim_end_matches(' ')),
    )
    .unwrap_or_else(|| vec![(0, row_count)]);
    for (start_row, end_row) in ranges {
        search_regex_range(handle, cols, start_row, end_row, &regex, &mut matches)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_prefilter_handles_ascii_unicode_sigma_kelvin_cjk_and_whitespace() {
        // Whitespace-only query disables prefilter so blank rows are never skipped.
        assert!(LinePrefilter::new("   ", true).is_none());
        assert!(LinePrefilter::new("   ", false).is_none());

        // Case-sensitive ASCII.
        let cs = LinePrefilter::new("Error", true).unwrap();
        assert!(cs.could_match("fatal Error on line 4"));
        assert!(!cs.could_match("fatal error on line 4"));

        // Case-insensitive 'k' matches Kelvin sign U+212A.
        let ci_k = LinePrefilter::new("k", false).unwrap();
        assert!(ci_k.could_match("temp 300K"));
        assert!(ci_k.could_match("OK"));
        assert!(!ci_k.could_match("hello world"));

        // Greek final sigma: "ος" must match "ΟΣΑ" (where lowercase is "οσα").
        let sigma = LinePrefilter::new("ος", false).unwrap();
        assert!(sigma.could_match("ΟΣΑ"));
        assert!(!sigma.could_match("ASCII only line"));

        // CJK skips ASCII lines immediately and matches CJK lines.
        let cjk = LinePrefilter::new("東京", false).unwrap();
        assert!(!cjk.could_match("pure ascii log output 12345"));
        assert!(cjk.could_match("flight to 東京 tomorrow"));
    }
}
