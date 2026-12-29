//! Shrinks a retained inline image instead of losing it.

use base64::{engine::general_purpose::STANDARD, Engine as _};

/// Longer edge, in pixels, of a retained image's thumbnail.
const THUMBNAIL_EDGE: u32 = 320;
/// Largest payload one kitty graphics command may carry.
const PART_BYTES: usize = 4096;

/// The kitty transmission `group` (every part of it) with its picture scaled down.
///
/// Only a PNG placed over an explicit number of columns and rows qualifies: it covers the same
/// cells at any pixel size. Any other image would move the text after it.
pub(super) fn thumbnail(group: &[u8]) -> Option<Vec<u8>> {
    let mut rest = group;
    let mut control = None;
    let mut payload = Vec::new();
    while !rest.is_empty() {
        let part = rest.strip_prefix(b"\x1b_G")?;
        let end = part.windows(2).position(|pair| pair == b"\x1b\\")?;
        let (command, next) = (&part[..end], &part[end + 2..]);
        let split = command.iter().position(|&byte| byte == b';')?;
        control.get_or_insert(&command[..split]);
        payload.extend_from_slice(&command[split + 1..]);
        rest = next;
    }
    let control = std::str::from_utf8(control?).ok()?;
    let value = |key: &str| {
        control
            .split(',')
            .filter_map(|pair| pair.split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
    };
    let sized = |key| value(key).is_some_and(|cells| cells != "0");
    let cropped = ["x", "y", "w", "h", "o"]
        .iter()
        .any(|key| value(key).is_some());
    if value("a") != Some("T")
        || value("f") != Some("100")
        || value("t").is_some_and(|medium| medium != "d")
        || !sized("c")
        || !sized("r")
        || cropped
    {
        return None;
    }
    let png = STANDARD.decode(&payload).ok()?;
    let small = ferryx_native_vt::png_decoder::png_thumbnail(&png, THUMBNAIL_EDGE)?;
    let encoded = STANDARD.encode(small);
    if encoded.len() >= payload.len() {
        return None;
    }
    let kept: Vec<&str> = control
        .split(',')
        .filter(|pair| !matches!(pair.split('=').next(), Some("m" | "s" | "v" | "S" | "O")))
        .collect();
    let mut head = kept.join(",") + ",";
    let mut out = Vec::with_capacity(encoded.len() + 256);
    let mut parts = encoded.as_bytes().chunks(PART_BYTES).peekable();
    while let Some(part) = parts.next() {
        let more = u8::from(parts.peek().is_some());
        out.extend_from_slice(format!("\x1b_G{head}m={more};").as_bytes());
        out.extend_from_slice(part);
        out.extend_from_slice(b"\x1b\\");
        head.clear();
    }
    Some(out)
}
