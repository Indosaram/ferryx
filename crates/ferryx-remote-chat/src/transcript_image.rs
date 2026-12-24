//! Pure transcript image resolution for reference-chat opaque image references.
//!
//! Each native history parser mints opaque `ReferenceImageRef` tokens without copying image bytes
//! onto the history page. This module resolves those tokens back to their inline media type and
//! decoded bytes directly from the owning transcript bytes:
//!
//! - `Pi`: `pi:<callId>:<index>` on the active `/tree` branch via [`pi_transcript_image`].
//! - `Omo` / `Omp`: `pi:<callId>:<index>` from linear `toolResult` image blocks.
//! - `Claude`: `<uuid>:<index>` from user `content` base64 image blocks.
//! - `Codex`: `codex-<sha256>` from inline `data:image/...;base64,...` values in user records.

use std::sync::OnceLock;

use base64::Engine as _;
use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::history_parse::{
    codex_data_image_pattern, codex_image_values, is_codex_image_ref,
    REFERENCE_CODEX_IMAGE_VALUE_LIMIT,
};
use crate::history_pi::pi_transcript_image;
use crate::types::ReferenceNativeHistoryKind;

const ALLOWED_IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// A decoded inline image resolved from a native agent transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedReferenceImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

/// Resolves an opaque `image_ref` minted by a native history parser against raw transcript bytes.
///
/// Returns `None` when the ref is malformed, belongs to an unsupported history kind, names a
/// disallowed media type, points at an abandoned branch (Pi), or has no matching inline payload.
pub fn resolve_reference_transcript_image(
    kind: ReferenceNativeHistoryKind,
    bytes: &[u8],
    image_ref: &str,
) -> Option<DecodedReferenceImage> {
    let image_ref = image_ref.trim();
    if image_ref.is_empty() {
        return None;
    }
    match kind {
        ReferenceNativeHistoryKind::Pi => {
            pi_transcript_image(bytes, image_ref).map(|image| DecodedReferenceImage {
                media_type: image.media_type,
                bytes: image.data,
            })
        }
        ReferenceNativeHistoryKind::Omo | ReferenceNativeHistoryKind::Omp => {
            resolve_pi_style_linear_image(bytes, image_ref)
        }
        ReferenceNativeHistoryKind::Claude => resolve_claude_image(bytes, image_ref),
        ReferenceNativeHistoryKind::Codex => resolve_codex_image(bytes, image_ref),
        _ => None,
    }
}

fn pi_image_ref_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^pi:([A-Za-z0-9_:.\-]{1,128}):(\d{1,3})$")
            .expect("static pi image ref pattern")
    })
}

fn tool_call_id_of(object: &Map<String, Value>) -> Option<&str> {
    object
        .get("toolCallId")
        .and_then(Value::as_str)
        .or_else(|| object.get("callId").and_then(Value::as_str))
}

fn collect_inline_pi_images<'a>(content: Option<&'a Value>, out: &mut Vec<(&'a str, &'a str)>) {
    let Some(blocks) = content.and_then(Value::as_array) else {
        return;
    };
    for block in blocks {
        let Some(obj) = block.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) != Some("image") {
            continue;
        }
        let Some(media_type) = obj
            .get("mimeType")
            .and_then(Value::as_str)
            .or_else(|| obj.get("media_type").and_then(Value::as_str))
        else {
            continue;
        };
        if !ALLOWED_IMAGE_TYPES.contains(&media_type) {
            continue;
        }
        let Some(data) = obj.get("data").and_then(Value::as_str) else {
            continue;
        };
        out.push((media_type, data));
    }
}

fn resolve_pi_style_linear_image(bytes: &[u8], image_ref: &str) -> Option<DecodedReferenceImage> {
    let captures = pi_image_ref_pattern().captures(image_ref)?;
    let call_id = captures.get(1)?.as_str();
    let index: usize = captures.get(2)?.as_str().parse().ok()?;

    for raw_line in bytes.split(|byte| *byte == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        if !line.contains(call_id) {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        if entry.get("display").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(message) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        if message.get("display").and_then(Value::as_bool) == Some(false) {
            continue;
        }

        let mut images = Vec::new();
        if message.get("role").and_then(Value::as_str) == Some("toolResult") {
            if tool_call_id_of(message) == Some(call_id) {
                collect_inline_pi_images(message.get("content"), &mut images);
            }
        } else if let Some(blocks) = message.get("content").and_then(Value::as_array) {
            for block in blocks {
                let Some(block_obj) = block.as_object() else {
                    continue;
                };
                if block_obj.get("type").and_then(Value::as_str) != Some("toolResult") {
                    continue;
                }
                if tool_call_id_of(block_obj) != Some(call_id) {
                    continue;
                }
                collect_inline_pi_images(block_obj.get("content"), &mut images);
            }
        }

        if let Some((media_type, data)) = images.into_iter().nth(index) {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(data)
                .ok()?;
            return Some(DecodedReferenceImage {
                media_type: media_type.to_string(),
                bytes: decoded,
            });
        }
    }
    None
}

fn resolve_claude_image(bytes: &[u8], image_ref: &str) -> Option<DecodedReferenceImage> {
    let (uuid, index_str) = image_ref.rsplit_once(':')?;
    if uuid.is_empty()
        || index_str.is_empty()
        || !index_str.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let index: usize = index_str.parse().ok()?;

    for raw_line in bytes.split(|byte| *byte == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        if !line.contains(uuid) {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("uuid").and_then(Value::as_str) != Some(uuid) {
            continue;
        }
        if entry.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(blocks) = entry
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let block = blocks.get(index)?;
        if block.get("type").and_then(Value::as_str) != Some("image") {
            return None;
        }
        let source = block.get("source").and_then(Value::as_object)?;
        if source.get("type").and_then(Value::as_str) != Some("base64") {
            return None;
        }
        let media_type = source.get("media_type").and_then(Value::as_str)?;
        if !ALLOWED_IMAGE_TYPES.contains(&media_type) {
            return None;
        }
        let data = source.get("data").and_then(Value::as_str)?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(data)
            .ok()?;
        return Some(DecodedReferenceImage {
            media_type: media_type.to_string(),
            bytes: decoded,
        });
    }
    None
}

fn resolve_codex_image(bytes: &[u8], image_ref: &str) -> Option<DecodedReferenceImage> {
    if !is_codex_image_ref(image_ref) {
        return None;
    }

    for raw_line in bytes.split(|byte| *byte == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if raw_line.is_empty() {
            continue;
        }
        let Ok(Value::Object(entry)) = serde_json::from_slice::<Value>(raw_line) else {
            continue;
        };
        for value in codex_image_values(&entry) {
            if value.is_empty()
                || value.contains('\0')
                || value.chars().count() > REFERENCE_CODEX_IMAGE_VALUE_LIMIT
            {
                continue;
            }
            let digest = format!("codex-{:x}", Sha256::digest(value.as_bytes()));
            if digest != image_ref {
                continue;
            }
            let captures = codex_data_image_pattern().captures(&value)?;
            let media_type = captures.get(1)?.as_str().to_string();
            let data = captures.get(2)?.as_str();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(data)
                .ok()?;
            return Some(DecodedReferenceImage {
                media_type,
                bytes: decoded,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_B64: &str = "iVBORw0KGgo=";
    const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n";

    #[test]
    fn claude_resolves_fixture_image_and_refuses_non_image_or_meta() {
        let normal = include_bytes!("fixtures/claude/normal.jsonl");
        let image = resolve_reference_transcript_image(
            ReferenceNativeHistoryKind::Claude,
            normal,
            "9c1b0f4a-0000-4000-8000-000000000013:1",
        )
        .expect("fixture image decodes");
        assert_eq!(image.media_type, "image/png");
        assert!(image.bytes.starts_with(PNG_BYTES));

        // Block 0 on the same record is text, not an image.
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Claude,
                normal,
                "9c1b0f4a-0000-4000-8000-000000000013:0",
            ),
            None
        );
        // Out of range index and unknown uuid both return None.
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Claude,
                normal,
                "9c1b0f4a-0000-4000-8000-000000000013:99",
            ),
            None
        );
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Claude,
                normal,
                "missing-uuid:0",
            ),
            None
        );

        let meta_and_svg = format!(
            concat!(
                r#"{{"type":"user","isMeta":true,"uuid":"u-meta","message":{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{png}"}}}}]}}}}"#,
                "\n",
                r#"{{"type":"user","uuid":"u-svg","message":{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/svg+xml","data":"PHN2Zz4="}}}}]}}}}"#,
                "\n"
            ),
            png = PNG_B64
        );
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Claude,
                meta_and_svg.as_bytes(),
                "u-meta:0",
            ),
            None
        );
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Claude,
                meta_and_svg.as_bytes(),
                "u-svg:0",
            ),
            None
        );
    }

    #[test]
    fn pi_resolves_only_active_branch_images() {
        let active = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"s1","timestamp":"2026-10-06T12:00:00Z","cwd":"/work"}}"#,
                "\n",
                r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"2026-10-06T12:00:01Z","message":{{"role":"toolResult","toolCallId":"call_img","content":[{{"type":"image","mimeType":"image/png","data":"{png}"}}]}}}}"#,
                "\n"
            ),
            png = PNG_B64
        );
        let decoded = resolve_reference_transcript_image(
            ReferenceNativeHistoryKind::Pi,
            active.as_bytes(),
            "pi:call_img:0",
        )
        .expect("pi active branch image decodes");
        assert_eq!(decoded.media_type, "image/png");
        assert_eq!(decoded.bytes, PNG_BYTES);
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Pi,
                active.as_bytes(),
                "pi:call_img:1",
            ),
            None
        );

        let branched = format!(
            concat!(
                r#"{{"type":"session","version":3,"id":"s1","timestamp":"2026-10-06T12:00:00Z","cwd":"/work"}}"#,
                "\n",
                r#"{{"type":"message","id":"e1","parentId":null,"timestamp":"2026-10-06T12:00:01Z","message":{{"role":"user","content":"root"}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e2","parentId":"e1","timestamp":"2026-10-06T12:00:02Z","message":{{"role":"toolResult","toolCallId":"call_abandoned","content":[{{"type":"image","mimeType":"image/png","data":"{png}"}}]}}}}"#,
                "\n",
                r#"{{"type":"message","id":"e3","parentId":"e1","timestamp":"2026-10-06T12:00:03Z","message":{{"role":"user","content":"new branch"}}}}"#,
                "\n"
            ),
            png = PNG_B64
        );
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Pi,
                branched.as_bytes(),
                "pi:call_abandoned:0",
            ),
            None
        );
    }

    #[test]
    fn omo_and_omp_resolve_flat_and_nested_tool_result_images() {
        let transcript = format!(
            concat!(
                r#"{{"type":"message","message":{{"role":"toolResult","toolCallId":"call_flat","content":[{{"type":"text","text":"ok"}},{{"type":"image","mimeType":"image/png","data":"{png}"}}]}}}}"#,
                "\n",
                r#"{{"type":"message","message":{{"role":"user","content":[{{"type":"toolResult","callId":"call_nested","content":[{{"type":"image","media_type":"image/jpeg","data":"{png}"}},{{"type":"image","mimeType":"image/svg+xml","data":"PHN2Zz4="}},{{"type":"image","mimeType":"image/webp","data":"{png}"}}]}}]}}}}"#,
                "\n"
            ),
            png = PNG_B64
        );

        for kind in [
            ReferenceNativeHistoryKind::Omo,
            ReferenceNativeHistoryKind::Omp,
        ] {
            let flat = resolve_reference_transcript_image(
                kind,
                transcript.as_bytes(),
                "pi:call_flat:0",
            )
            .expect("flat toolResult image");
            assert_eq!(flat.media_type, "image/png");
            assert_eq!(flat.bytes, PNG_BYTES);

            let first_nested = resolve_reference_transcript_image(
                kind,
                transcript.as_bytes(),
                "pi:call_nested:0",
            )
            .expect("first nested toolResult image");
            assert_eq!(first_nested.media_type, "image/jpeg");
            assert_eq!(first_nested.bytes, PNG_BYTES);

            // Disallowed SVG is skipped so index 1 addresses the webp image, matching the parser.
            let second_nested = resolve_reference_transcript_image(
                kind,
                transcript.as_bytes(),
                "pi:call_nested:1",
            )
            .expect("second nested toolResult image");
            assert_eq!(second_nested.media_type, "image/webp");
            assert_eq!(second_nested.bytes, PNG_BYTES);
        }
    }

    #[test]
    fn codex_resolves_inline_data_uris_and_skips_local_paths() {
        let data_png = format!("data:image/png;base64,{PNG_B64}");
        let data_webp = format!("data:image/webp;base64,{PNG_B64}");
        let local_path = "/Users/dev/shot.png";
        let png_ref = format!("codex-{:x}", Sha256::digest(data_png.as_bytes()));
        let webp_ref = format!("codex-{:x}", Sha256::digest(data_webp.as_bytes()));
        let path_ref = format!("codex-{:x}", Sha256::digest(local_path.as_bytes()));

        let transcript = format!(
            concat!(
                r#"{{"timestamp":"2026-10-06T12:00:01Z","type":"event_msg","payload":{{"type":"user_message","kind":"plain","message":"look","local_images":["{local}","{png}"]}}}}"#,
                "\n",
                r#"{{"timestamp":"2026-10-06T12:00:02Z","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_image","image_url":"{webp}"}}]}}}}"#,
                "\n"
            ),
            local = local_path,
            png = data_png,
            webp = data_webp
        );

        let png = resolve_reference_transcript_image(
            ReferenceNativeHistoryKind::Codex,
            transcript.as_bytes(),
            &png_ref,
        )
        .expect("codex event_msg inline png decodes");
        assert_eq!(png.media_type, "image/png");
        assert_eq!(png.bytes, PNG_BYTES);

        let webp = resolve_reference_transcript_image(
            ReferenceNativeHistoryKind::Codex,
            transcript.as_bytes(),
            &webp_ref,
        )
        .expect("codex response_item inline webp decodes");
        assert_eq!(webp.media_type, "image/webp");
        assert_eq!(webp.bytes, PNG_BYTES);

        // Local filesystem paths are never read directly by the pure transcript decoder.
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Codex,
                transcript.as_bytes(),
                &path_ref,
            ),
            None
        );
        // Malformed ref or unsupported kind returns None.
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Codex,
                transcript.as_bytes(),
                "not-a-codex-ref",
            ),
            None
        );
        assert_eq!(
            resolve_reference_transcript_image(
                ReferenceNativeHistoryKind::Unavailable,
                transcript.as_bytes(),
                &png_ref,
            ),
            None
        );
    }
}
