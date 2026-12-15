//! The headless half of the file-preview contract: the text bounds, strict text decoding and
//! line counting. The desktop preview (`ipc::file_preview`) and the gateway's read-only phone
//! worktree file read (`remote::worktree_file_read`, also served by headless `ferryx-cli`
//! daemons) share it, so both refuse exactly the same binary and oversize content.
//! It holds no file access.
use serde::{Deserialize, Serialize};

/// Text encodings that decode successfully. Anything else is refused: `UnsupportedEncoding` in
/// the desktop preview, `FILE_BINARY` on the phone worktree file read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilePreviewEncoding {
    #[serde(rename = "utf-8")]
    Utf8,
    #[serde(rename = "utf-16le")]
    Utf16Le,
    #[serde(rename = "utf-16be")]
    Utf16Be,
}

/// Frozen resource bounds. The backend enforces every one of these.
pub mod limits {
    /// Text/Markdown hard ceiling: 2 MiB, reported as `TooLarge` with no truncation.
    pub const TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;
    /// Rendered line ceiling before `TooLarge`.
    pub const MAX_RENDERED_LINES: usize = 50_000;
    /// Compressed image ceiling: 100 MiB.
    pub const IMAGE_MAX_BYTES: u64 = 32 * 1024 * 1024;
    /// Decoded image ceiling: 40 megapixels per frame.
    pub const IMAGE_MAX_PIXELS: u64 = 40_000_000;
    /// Per-axis image ceiling: 16,384 pixels on width or height.
    pub const IMAGE_MAX_AXIS: u32 = 16_384;
    /// Bytes inspected for image signature/dimension headers (covers EXIF-heavy JPEGs).
    pub const IMAGE_HEADER_PROBE: usize = 64 * 1024;
    /// Markdown child image handles per main handle.
    pub const MAX_CHILD_HANDLES: usize = 32;
    /// Concurrent capability media requests before HTTP 429.
    pub const MAX_CONCURRENT_MEDIA_REQUESTS: usize = 8;
    /// HTTP streaming chunk size; no whole-file allocation.
    pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;
}

/// True when the first 8 bytes match the Apple binary property list header `bplist00`.
pub fn is_binary_plist(prefix: &[u8]) -> bool {
    prefix.starts_with(b"bplist00")
}

/// Strict text decoding: UTF-8 (with or without BOM) and BOM-tagged UTF-16
/// LE/BE. Anything else - other encodings, malformed sequences, NUL bytes or
/// control-heavy binary - is refused rather than lossily decoded.
pub fn decode_text(bytes: &[u8]) -> Option<(String, FilePreviewEncoding)> {
    if is_binary_plist(bytes) {
        return None;
    }
    let (text, encoding) = if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        (
            decode_utf16(rest, u16::from_le_bytes)?,
            FilePreviewEncoding::Utf16Le,
        )
    } else if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        (
            decode_utf16(rest, u16::from_be_bytes)?,
            FilePreviewEncoding::Utf16Be,
        )
    } else {
        let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        (
            std::str::from_utf8(rest).ok()?.to_string(),
            FilePreviewEncoding::Utf8,
        )
    };
    if is_binary_like(&text) {
        return None;
    }
    Some((text, encoding))
}

fn decode_utf16(bytes: &[u8], convert: fn([u8; 2]) -> u16) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| convert(*pair))
        .collect();
    String::from_utf16(&units).ok()
}

/// A NUL byte, or more than 1% control characters, marks binary content.
fn is_binary_like(text: &str) -> bool {
    if text.contains('\0') {
        return true;
    }
    let mut total = 0usize;
    let mut control = 0usize;
    for scalar in text.chars() {
        total += 1;
        if scalar.is_control() && !matches!(scalar, '\n' | '\r' | '\t' | '\u{b}' | '\u{c}') {
            control += 1;
        }
    }
    total > 0 && control * 100 > total
}

/// Counts lines with the same universal-newline rule the renderer uses:
/// \r\n, lone \r and lone \n each end exactly one line, so CR-only files
/// cannot exceed the rendered-line budget.
pub fn count_lines(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut lines = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\r' => {
                lines += 1;
                if bytes.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
            }
            b'\n' => lines += 1,
            _ => {}
        }
        i += 1;
    }
    if bytes.ends_with(b"\n") || bytes.ends_with(b"\r") {
        lines
    } else {
        lines + 1
    }
}
