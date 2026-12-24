//! Safe clipboard paste classification, sanitization, and encoding.

use std::ffi::c_void;
use std::ptr::NonNull;

use serde::{Deserialize, Serialize};

use super::error::NativeTerminalError;
use super::sys::ffi::{ghostty_paste_encode, ghostty_paste_is_safe, ghostty_terminal_get};
use super::sys::types::{
    GhosttyTerminalImpl, GhosttyTerminalModeConfig, GHOSTTY_MODE_BRACKETED_PASTE,
    GHOSTTY_TERMINAL_DATA_MODE,
};

/// Byte threshold at or above which an otherwise clean paste prompts for confirmation.
pub const LARGE_PASTE_BYTES: usize = 16 * 1024;

/// Visible glyph used for ASCII ESC (`0x1B`) in paste warning previews.
pub const VISIBLE_ESC: char = '\u{241B}'; // ␛
/// Visible glyph used for ASCII BEL (`0x07`) in paste warning previews.
pub const VISIBLE_BEL: char = '\u{2407}'; // ␇
/// Visible glyph used for ASCII NUL (`0x00`) in paste warning previews.
pub const VISIBLE_NUL: char = '\u{2400}'; // ␀
/// Visible glyph used for ASCII DEL (`0x7F`) in paste warning previews.
pub const VISIBLE_DEL: char = '\u{2421}'; // ␡

/// Terminal context at the moment a clipboard paste is attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PasteContext {
    /// Whether the terminal application currently has bracketed paste mode enabled.
    pub bracketed: bool,
    /// Whether the cursor is currently at an interactive shell prompt.
    pub at_shell_prompt: bool,
}

/// Reason a clipboard payload is classified as [`PasteDecision::Dangerous`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasteHazard {
    NulByte,
    BracketedPasteEnd,
    BracketedPasteStart,
    ControlSequence,
}

/// Safety classification result for a clipboard payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PasteDecision {
    Clean(String),
    Dangerous {
        raw: String,
        sanitized: String,
        preview: String,
        reasons: Vec<PasteHazard>,
    },
    Large {
        bytes: usize,
        text: String,
        #[serde(rename = "lineCount")]
        line_count: usize,
    },
}

/// Normalizes CRLF and bare CR line endings to LF.
pub fn normalize_line_endings(text: &str) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.to_string()
    }
}

/// Converts internal line endings to VT NEL (`ESC E`) for non-bracketed safe multiline paste.
pub fn encode_non_bracketed_multiline(text: &str) -> String {
    normalize_line_endings(text).replace('\n', "\x1bE")
}

/// Returns true when `text` is a single URL token with no internal whitespace.
fn is_single_url_token(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    const SCHEMES: &[&str] = &[
        "http://",
        "https://",
        "ftp://",
        "file://",
        "ssh://",
        "git://",
        "gemini://",
        "gopher://",
        "ipfs://",
        "ipns://",
        "mailto:",
    ];
    SCHEMES.iter().any(|scheme| lower.starts_with(scheme))
}

fn url_has_shell_metacharacters(url: &str) -> bool {
    url.chars()
        .any(|c| matches!(c, '&' | '?' | ';' | '(' | ')' | '\''))
}

/// POSIX single-quotes a URL for safe insertion at a shell prompt.
///
/// Escapes embedded single quotes as `'\''` and rejects embedded NUL bytes.
pub fn quote_url_for_prompt(url: &str) -> Result<String, &'static str> {
    if url.contains('\0') {
        return Err("URL contains embedded NUL byte");
    }
    let mut quoted = String::with_capacity(url.len() + 2);
    quoted.push('\'');
    for ch in url.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    Ok(quoted)
}

fn push_reason(reasons: &mut Vec<PasteHazard>, hazard: PasteHazard) {
    if !reasons.contains(&hazard) {
        reasons.push(hazard);
    }
}

/// Detects paste hazards in normalized text.
fn detect_hazards(text: &str) -> Vec<PasteHazard> {
    let mut reasons = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with("\x1b[201~") || text[i..].starts_with("\u{009B}201~") {
            push_reason(&mut reasons, PasteHazard::BracketedPasteEnd);
            i += if bytes[i] == 0x1B { 6 } else { 7 };
            continue;
        }
        if text[i..].starts_with("\x1b[200~") || text[i..].starts_with("\u{009B}200~") {
            push_reason(&mut reasons, PasteHazard::BracketedPasteStart);
            i += if bytes[i] == 0x1B { 6 } else { 7 };
            continue;
        }
        let ch = text[i..].chars().next().expect("valid char boundary");
        let code = ch as u32;
        if ch == '\0' {
            push_reason(&mut reasons, PasteHazard::NulByte);
        } else if (code < 0x20 && ch != '\t' && ch != '\n' && ch != '\r')
            || code == 0x7F
            || (0x80..=0x9F).contains(&code)
        {
            push_reason(&mut reasons, PasteHazard::ControlSequence);
        }
        i += ch.len_utf8();
    }
    reasons
}

/// Strips bracketed-paste markers and unsafe C0/C1/DEL control characters from text.
pub fn sanitize_paste_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("\x1b[201~") || rest.starts_with("\x1b[200~") {
            i += 6;
            continue;
        }
        if rest.starts_with("\u{009B}201~") || rest.starts_with("\u{009B}200~") {
            i += 7;
            continue;
        }
        let ch = rest.chars().next().expect("valid char boundary");
        let code = ch as u32;
        let is_unsafe = code == 0x00
            || (code < 0x20 && ch != '\t' && ch != '\n' && ch != '\r')
            || code == 0x7F
            || (0x80..=0x9F).contains(&code);
        if !is_unsafe {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

/// Renders control characters as visible glyphs (`␛`, `␇`, `␀`, `␡`, etc.) for UI preview.
pub fn render_visible_preview(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        match ch {
            '\x1b' => out.push(VISIBLE_ESC),
            '\x07' => out.push(VISIBLE_BEL),
            '\0' => out.push(VISIBLE_NUL),
            '\x7f' => out.push(VISIBLE_DEL),
            '\t' | '\n' | '\r' => out.push(ch),
            '\u{009B}' => {
                out.push(VISIBLE_ESC);
                out.push('[');
            }
            _ if code < 0x20 => {
                if let Some(pic) = char::from_u32(0x2400 + code) {
                    out.push(pic);
                }
            }
            _ if (0x80..=0x9F).contains(&code) => {
                out.push_str(&format!("\\x{code:02X}"));
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Classifies clipboard text into [`PasteDecision::Dangerous`], [`PasteDecision::Large`],
/// or [`PasteDecision::Clean`].
///
/// Hazards are always evaluated **before** the [`LARGE_PASTE_BYTES`] check so that a large
/// payload containing escape/control breakouts is never misclassified as merely large.
pub fn classify_paste(text: &str, ctx: PasteContext) -> PasteDecision {
    let normalized = normalize_line_endings(text);
    let reasons = detect_hazards(&normalized);
    if !reasons.is_empty() {
        let sanitized = sanitize_paste_text(&normalized);
        let preview = render_visible_preview(&normalized);
        return PasteDecision::Dangerous {
            raw: normalized,
            sanitized,
            preview,
            reasons,
        };
    }

    if normalized.len() >= LARGE_PASTE_BYTES {
        let line_count = normalized.split('\n').count();
        return PasteDecision::Large {
            bytes: normalized.len(),
            text: normalized,
            line_count,
        };
    }

    if ctx.at_shell_prompt
        && is_single_url_token(&normalized)
        && url_has_shell_metacharacters(&normalized)
    {
        if let Ok(quoted) = quote_url_for_prompt(normalized.trim()) {
            return PasteDecision::Clean(quoted);
        }
    }

    PasteDecision::Clean(normalized)
}

pub fn paste_is_safe(text: &str) -> bool {
    // SAFETY: Category: Buffer Borrowing across FFI.
    // Invariant: text.as_ptr() is valid for text.len() bytes and borrowed synchronously.
    unsafe { ghostty_paste_is_safe(text.as_ptr(), text.len()) }
}

pub fn bracketed_paste_enabled(
    handle: NonNull<GhosttyTerminalImpl>,
) -> Result<bool, NativeTerminalError> {
    let mut config = GhosttyTerminalModeConfig {
        mode: GHOSTTY_MODE_BRACKETED_PASTE,
        value: false,
    };
    // SAFETY: Category: Foreign Sized Data Extraction.
    // Invariant: config.mode is initialized and &mut config matches GhosttyTerminalModeConfig.
    let result = unsafe {
        ghostty_terminal_get(
            handle.as_ptr(),
            GHOSTTY_TERMINAL_DATA_MODE,
            &mut config as *mut GhosttyTerminalModeConfig as *mut c_void,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_terminal_get(ModeBracketedPaste)")?;
    Ok(config.value)
}

pub fn encode_paste(
    handle: NonNull<GhosttyTerminalImpl>,
    text: &str,
) -> Result<Vec<u8>, NativeTerminalError> {
    encode_paste_with_override(handle, text, None)
}

pub fn encode_paste_with_override(
    handle: NonNull<GhosttyTerminalImpl>,
    text: &str,
    bracketed_override: Option<bool>,
) -> Result<Vec<u8>, NativeTerminalError> {
    let normalized = normalize_line_endings(text);

    let is_multiline = normalized.contains('\n');
    let bracketed = match bracketed_override {
        Some(val) => val,
        None => bracketed_paste_enabled(handle)? || is_multiline,
    };

    let mut input = normalized.as_bytes().to_vec();
    let input_ptr = if input.is_empty() {
        std::ptr::null_mut()
    } else {
        input.as_mut_ptr()
    };
    let mut required = 0usize;

    // SAFETY: Category: Foreign Buffer Size Query.
    // Invariant: input_ptr is null for empty input or writable for input.len() bytes; out buffer is intentionally null.
    let query = unsafe {
        ghostty_paste_encode(
            input_ptr,
            input.len(),
            bracketed,
            std::ptr::null_mut(),
            0,
            &mut required,
        )
    };
    match NativeTerminalError::from_c_result(query, "ghostty_paste_encode(size)") {
        Err(NativeTerminalError::OutOfSpace) => {}
        other => other?,
    }

    let mut output = vec![0u8; required];
    let output_ptr = if output.is_empty() {
        std::ptr::null_mut()
    } else {
        output.as_mut_ptr()
    };
    let mut written = 0usize;
    // SAFETY: Category: Foreign Buffer Encoding.
    // Invariant: input is writable for input.len(); output is writable for output.len(); lengths remain stable synchronously.
    let result = unsafe {
        ghostty_paste_encode(
            input_ptr,
            input.len(),
            bracketed,
            output_ptr,
            output.len(),
            &mut written,
        )
    };
    NativeTerminalError::from_c_result(result, "ghostty_paste_encode")?;
    output.truncate(written);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_plain_text_passes_through_with_lf_normalization() {
        let decision = classify_paste("hello\r\nworld\r!", PasteContext::default());
        assert_eq!(
            decision,
            PasteDecision::Clean("hello\nworld\n!".to_string())
        );
    }

    #[test]
    fn detects_bracketed_paste_end_and_nested_start_in_7bit_and_c1() {
        for (payload, expected_hazard) in [
            ("safe\x1b[201~rm -rf /", PasteHazard::BracketedPasteEnd),
            ("safe\u{009B}201~whoami", PasteHazard::BracketedPasteEnd),
            ("safe\x1b[200~nested", PasteHazard::BracketedPasteStart),
            ("safe\u{009B}200~nested", PasteHazard::BracketedPasteStart),
        ] {
            match classify_paste(
                payload,
                PasteContext {
                    bracketed: true,
                    at_shell_prompt: true,
                },
            ) {
                PasteDecision::Dangerous {
                    sanitized,
                    preview,
                    reasons,
                    ..
                } => {
                    assert!(
                        reasons.contains(&expected_hazard),
                        "expected {expected_hazard:?} in {reasons:?} for {payload:?}"
                    );
                    assert!(
                        preview.contains(VISIBLE_ESC),
                        "preview missing ␛: {preview:?}"
                    );
                    assert!(!sanitized.contains('\x1b'));
                    assert!(!sanitized.contains('\u{009B}'));
                    assert!(!sanitized.contains("201~"));
                    assert!(!sanitized.contains("200~"));
                }
                other => panic!("expected Dangerous for {payload:?}, got {other:?}"),
            }
        }
    }

    #[test]
    fn detects_c0_c1_and_nul_controls_and_renders_visible_markers() {
        let payload = "a\x07b\x1bc\0d\u{0085}e";
        match classify_paste(payload, PasteContext::default()) {
            PasteDecision::Dangerous {
                sanitized,
                preview,
                reasons,
                ..
            } => {
                assert!(reasons.contains(&PasteHazard::ControlSequence));
                assert!(reasons.contains(&PasteHazard::NulByte));
                assert_eq!(sanitized, "abcde");
                assert!(preview.contains(VISIBLE_BEL));
                assert!(preview.contains(VISIBLE_ESC));
                assert!(preview.contains(VISIBLE_NUL));
                assert!(preview.contains("\\x85"));
            }
            other => panic!("expected Dangerous, got {other:?}"),
        }
    }

    #[test]
    fn dangerous_is_evaluated_before_large() {
        let mut payload = "a".repeat(LARGE_PASTE_BYTES + 1024);
        payload.push_str("\x1b[201~echo pwned");
        match classify_paste(&payload, PasteContext::default()) {
            PasteDecision::Dangerous { reasons, .. } => {
                assert!(reasons.contains(&PasteHazard::BracketedPasteEnd));
            }
            other => panic!("expected Dangerous before Large, got {other:?}"),
        }

        let mut c1_payload = "b".repeat(LARGE_PASTE_BYTES + 2048);
        c1_payload.push_str("\u{009B}201~echo pwned");
        match classify_paste(&c1_payload, PasteContext::default()) {
            PasteDecision::Dangerous { reasons, .. } => {
                assert!(reasons.contains(&PasteHazard::BracketedPasteEnd));
            }
            other => panic!("expected Dangerous before Large for C1 CSI, got {other:?}"),
        }
    }

    #[test]
    fn clean_large_paste_returns_large_with_byte_and_line_counts() {
        let line = "abcdefghij\n";
        let payload = line.repeat((LARGE_PASTE_BYTES / line.len()) + 5);
        assert!(payload.len() >= LARGE_PASTE_BYTES);
        match classify_paste(&payload, PasteContext::default()) {
            PasteDecision::Large {
                bytes,
                text,
                line_count,
            } => {
                assert_eq!(bytes, payload.len());
                assert_eq!(text.len(), payload.len());
                assert_eq!(line_count, payload.split('\n').count());
            }
            other => panic!("expected Large, got {other:?}"),
        }
    }

    #[test]
    fn quotes_single_url_with_metacharacters_at_shell_prompt() {
        let url = "https://example.com/search?q=1&foo=bar'baz";
        let decision = classify_paste(
            url,
            PasteContext {
                bracketed: false,
                at_shell_prompt: true,
            },
        );
        assert_eq!(
            decision,
            PasteDecision::Clean("'https://example.com/search?q=1&foo=bar'\\''baz'".to_string())
        );

        let no_prompt = classify_paste(
            url,
            PasteContext {
                bracketed: false,
                at_shell_prompt: false,
            },
        );
        assert_eq!(no_prompt, PasteDecision::Clean(url.to_string()));
    }

    #[test]
    fn quote_url_for_prompt_rejects_nul_byte() {
        assert!(quote_url_for_prompt("https://example.com/\0bad").is_err());
    }

    #[test]
    fn non_bracketed_multiline_encodes_newlines_as_nel() {
        assert_eq!(
            encode_non_bracketed_multiline("a\r\nb\nc\rd"),
            "a\x1bEb\x1bEc\x1bEd"
        );
    }
}
