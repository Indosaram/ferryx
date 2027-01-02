//! Replays a file drop inside a system webview tab.
//!
//! # Why this is not Linux-only
//!
//! The platform webview cannot be handed an OS file drop as a `File` without native glue, and on
//! Windows and Linux the shell consumes the drop at app level, so a browser pane never sees it.
//! Delivering the drop as a synthetic `DragEvent` sequence with a `DataTransfer` the page can read
//! is what Chrome itself does for a real drop, and it is the one path every engine shares.
//! The Linux window destination (`crate::linux_file_drop`) and the Windows app-level drop both
//! call this.

use base64::Engine as _;

/// A JS string literal for `value`, escaped so a path can never end the literal early.
pub(crate) fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Maximum aggregate payload size inlined into a synthetic `DataTransfer` across all dropped
/// files (32 MiB) so a large or multi-file drop cannot exhaust memory.
const MAX_INLINE_DROP_TOTAL_BYTES: u64 = 32 * 1024 * 1024;

/// Formats a local filesystem path as a valid percent-encoded `file://` URI on POSIX and Windows
/// (including Windows UNC paths `\\server\share\file` -> `file://server/share/file`).
fn path_to_file_uri(path: &str) -> String {
    if let Ok(url) = url::Url::from_file_path(path) {
        return url.into();
    }
    // Cross-platform fallback (e.g. Windows paths formatted in unit tests on Unix, or relative paths).
    let normalized = path.replace('\\', "/");
    let encode_segment = |segment: &str| {
        let mut out = String::with_capacity(segment.len());
        for byte in segment.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b':' => {
                    out.push(byte as char);
                }
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    };
    if let Some(unc) = normalized.strip_prefix("//") {
        let encoded: String = unc
            .split('/')
            .map(encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        format!("file://{encoded}")
    } else if let Some(abs) = normalized.strip_prefix('/') {
        let encoded: String = abs
            .split('/')
            .map(encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        format!("file:///{encoded}")
    } else {
        let encoded: String = normalized
            .split('/')
            .map(encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        format!("file:///{encoded}")
    }
}

fn read_bounded_file(path: &str, remaining: &mut u64) -> Vec<u8> {
    use std::io::Read as _;
    if *remaining == 0 {
        return Vec::new();
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    if !meta.is_file() || meta.len() > *remaining {
        return Vec::new();
    }
    let limit = *remaining;
    let mut raw = Vec::new();
    // Read up to `limit + 1` bytes so a concurrent writer expanding the file past the cap
    // cannot bypass the aggregate budget (TOCTOU-safe).
    if file
        .take(limit.saturating_add(1))
        .read_to_end(&mut raw)
        .is_err()
    {
        return Vec::new();
    }
    if (raw.len() as u64) > limit {
        return Vec::new();
    }
    *remaining = remaining.saturating_sub(raw.len() as u64);
    raw
}

/// Builds the script that replays a file drop inside a system-webview tab.
///
/// The page receives the same sequence a Chromium drop produces (`dragenter`, `dragover`,
/// `drop`) with a `DataTransfer` whose `files` holds one entry per dropped path, named after the
/// file, so a handler that reads `dataTransfer.files` behaves identically on both engines.
pub(crate) fn file_drop_script(paths: &[String], point: (f64, f64)) -> String {
    // The page is given the file's real bytes, not an empty placeholder: a handler that reads
    // `files[0].size` or the contents must see what the file manager actually dropped.
    let mut remaining_budget = MAX_INLINE_DROP_TOTAL_BYTES;
    let files: Vec<String> = paths
        .iter()
        .map(|path| {
            let name = std::path::Path::new(path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            let raw = read_bounded_file(path, &mut remaining_budget);
            let bytes = base64::engine::general_purpose::STANDARD.encode(raw);
            format!(
                "{{ name: {}, bytes: {} }}",
                json_string(&name),
                json_string(&bytes)
            )
        })
        .collect();
    let files = files.join(",");
    let uris = paths
        .iter()
        .map(|path| json_string(&path_to_file_uri(path)))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        r#"(() => {{
  const uris = [{uris}];
  const files = [{files}];
  const data = new DataTransfer();
  for (const file of files) {{
    const raw = atob(file.bytes);
    const buffer = new Uint8Array(raw.length);
    for (let i = 0; i < raw.length; i += 1) buffer[i] = raw.charCodeAt(i);
    data.items.add(new File([buffer], file.name));
  }}
  data.setData('text/uri-list', uris.join('\r\n'));
  const target = document.elementFromPoint({x}, {y}) || document.body;
  for (const type of ['dragenter', 'dragover', 'drop']) {{
    target.dispatchEvent(new DragEvent(type, {{ bubbles: true, cancelable: true, dataTransfer: data }}));
  }}
}})();"#,
        x = point.0,
        y = point.1
    )
}

#[cfg(test)]
mod tests {
    use super::{file_drop_script, json_string, path_to_file_uri, read_bounded_file};

    #[test]
    fn the_drop_script_carries_the_file_bytes_and_its_name() {
        let dir = std::env::temp_dir().join("ferryx-drop-script-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("upload-fixture.txt");
        std::fs::write(&path, b"0123456789").unwrap();
        let script = file_drop_script(&[path.to_string_lossy().into_owned()], (845.0, 817.0));
        assert!(script.contains("name: \"upload-fixture.txt\""));
        // 10 bytes of '0123456789' as base64, so files[0].size is the real 10.
        assert!(script.contains("bytes: \"MDEyMzQ1Njc4OQ==\""));
        assert!(script.contains("new DataTransfer()"));
        assert!(script.contains("'drop'"));
        assert!(script.contains("elementFromPoint(845, 817)"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_with_quotes_or_backslashes_is_escaped_not_broken() {
        // A Windows-style or quoted name must not terminate the JSON string early.
        assert_eq!(json_string("a\"b"), "\"a\\\"b\"");
        assert_eq!(json_string("a\\b"), "\"a\\\\b\"");
        assert_eq!(json_string("a\u{1}b"), "\"a\\u0001b\"");
    }

    #[test]
    fn path_to_file_uri_percent_encodes_special_chars_and_handles_unc() {
        assert_eq!(
            path_to_file_uri("/tmp/my file #1?100%.txt"),
            "file:///tmp/my%20file%20%231%3F100%25.txt"
        );
        assert_eq!(
            path_to_file_uri(r"\\fileserver\share\my #doc.pdf"),
            "file://fileserver/share/my%20%23doc.pdf"
        );
    }

    #[test]
    fn read_bounded_file_enforces_aggregate_budget() {
        let dir = std::env::temp_dir().join("ferryx-drop-budget-test");
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.bin");
        let b = dir.join("b.bin");
        std::fs::write(&a, b"123456").unwrap();
        std::fs::write(&b, b"abcdef").unwrap();
        let mut remaining = 10u64;
        assert_eq!(
            read_bounded_file(&a.to_string_lossy(), &mut remaining),
            b"123456"
        );
        assert_eq!(remaining, 4);
        assert!(
            read_bounded_file(&b.to_string_lossy(), &mut remaining).is_empty(),
            "second file exceeding remaining aggregate budget must not be read"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
