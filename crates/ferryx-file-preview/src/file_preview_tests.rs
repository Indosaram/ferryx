//! Contract tests for [`crate::file_preview`] (plan task 1).
//!
//! Every test observes a frozen requirement: retained-descriptor identity,
//! resource bounds, decoder strictness, window/handle isolation, Markdown child
//! containment and the exact bytes/headers of the loopback range service.
//! No test sleeps: HTTP cancellation is proven by reading the first streamed
//! chunk, revoking, and observing the truncated delivery.
use super::*;
use crate::contract::{limits, FilePreviewEncoding, FilePreviewKind};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tempfile::TempDir;

const WINDOW: &str = "main";

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent");
    }
    let mut file = std::fs::File::create(&path).expect("create fixture");
    file.write_all(bytes).expect("write fixture");
    path
}

fn request(dir: &Path, path: &str) -> FilePreviewOpenRequest {
    request_owned(dir, path, "")
}

fn request_owned(dir: &Path, path: &str, owner_id: &str) -> FilePreviewOpenRequest {
    FilePreviewOpenRequest {
        window_label: WINDOW.to_string(),
        owner_id: owner_id.to_string(),
        path: path.to_string(),
        cwd: Some(dir.to_path_buf()),
        line: None,
        col: None,
    }
}

async fn service() -> Arc<FilePreviewService> {
    FilePreviewService::start()
        .await
        .expect("capability server starts on loopback")
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client")
}

fn reason_of(error: &IpcError) -> String {
    error
        .details
        .as_ref()
        .and_then(|details| details.get("reason"))
        .and_then(|reason| reason.as_str())
        .unwrap_or("<missing>")
        .to_string()
}

#[test]
fn eperm_under_a_tcc_protected_folder_requires_full_disk_access() {
    let home = Path::new("/Users/someone");
    let eperm = std::io::Error::from_raw_os_error(libc::EPERM);
    let eacces = std::io::Error::from_raw_os_error(libc::EACCES);
    for protected in [
        "/Users/someone/Documents/notes.md",
        "/Users/someone/Desktop/a.txt",
        "/Users/someone/Library/Mail/V10/x",
        "/Users/someone/Library/Application Support/com.apple.TCC/TCC.db",
        "/Volumes/External/readme.md",
    ] {
        assert!(
            full_disk_access_required(&eperm, Path::new(protected), Some(home)),
            "{protected}"
        );
        assert!(
            !full_disk_access_required(&eacces, Path::new(protected), Some(home)),
            "EACCES is a mode-bit refusal: {protected}"
        );
    }
    for unprotected in [
        "/Users/someone/code/project/README.md",
        "/Users/someone/DocumentsArchive/a.txt",
        "/tmp/a.txt",
    ] {
        assert!(
            !full_disk_access_required(&eperm, Path::new(unprotected), Some(home)),
            "{unprotected}"
        );
    }
    assert!(!full_disk_access_required(
        &eperm,
        Path::new("/Users/someone/Documents/a"),
        None
    ));
}

#[test]
fn io_failure_reports_the_full_disk_access_flag_as_a_machine_field() {
    let error = io_failure(
        &std::io::Error::from_raw_os_error(libc::EACCES),
        Path::new("/tmp/locked.txt"),
    );
    assert_eq!(reason_of(&error), "PermissionDenied");
    let details = error.details.as_ref().expect("machine details");
    assert_eq!(details["fullDiskAccessRequired"], serde_json::json!(false));
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        let pixels = vec![0u8; (width as usize) * (height as usize) * 4];
        writer.write_image_data(&pixels).expect("png data");
    }
    out
}

fn gif_bytes(width: u16, height: u16) -> Vec<u8> {
    let mut out = b"GIF89a".to_vec();
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(&[0x00, 0x00, 0x00]);
    out
}

fn webp_vp8x_bytes(width: u32, height: u32) -> Vec<u8> {
    let mut out = b"RIFF".to_vec();
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(b"WEBPVP8X");
    out.extend_from_slice(&10u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    let w = width - 1;
    let h = height - 1;
    out.extend_from_slice(&w.to_le_bytes()[..3]);
    out.extend_from_slice(&h.to_le_bytes()[..3]);
    out
}

fn jpeg_bytes(width: u16, height: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[0x03, 0x01, 0x11, 0x00, 0x02, 0x11, 0x01, 0x03, 0x11, 0x01]);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

fn mp4_bytes(len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    out[..12].copy_from_slice(b"\0\0\0\x18ftypisom");
    out
}

// ---------------------------------------------------------------- pure units

#[test]
fn range_header_parses_the_three_supported_single_forms() {
    assert_eq!(
        parse_range_header("bytes=2-5", 10),
        RangeOutcome::Satisfiable { start: 2, end: 5 }
    );
    assert_eq!(
        parse_range_header("bytes=4-", 10),
        RangeOutcome::Satisfiable { start: 4, end: 9 }
    );
    assert_eq!(
        parse_range_header("bytes=-3", 10),
        RangeOutcome::Satisfiable { start: 7, end: 9 }
    );
    // suffix longer than the file clamps to the whole file
    assert_eq!(
        parse_range_header("bytes=-50", 10),
        RangeOutcome::Satisfiable { start: 0, end: 9 }
    );
    // end beyond EOF clamps
    assert_eq!(
        parse_range_header("bytes=8-99", 10),
        RangeOutcome::Satisfiable { start: 8, end: 9 }
    );
}

#[test]
fn range_header_rejects_multi_malformed_and_unsatisfiable_forms() {
    // R11: RFC 9110 §14.2: multi-range, unknown units, and malformed grammar are Ignored
    for raw in [
        "bytes=0-1,4-5",
        "bytes=abc",
        "items=0-1",
        "bytes=",
        "bytes=-",
        "bytes=5-2",
        "bytes=99999999999999999999-",
    ] {
        assert_eq!(
            parse_range_header(raw, 10),
            RangeOutcome::Ignored,
            "range {raw} must be ignored per RFC 9110"
        );
    }
    // Zero suffix-length is unsatisfiable
    assert_eq!(
        parse_range_header("bytes=-0", 10),
        RangeOutcome::Unsatisfiable
    );
    // start at or past EOF is unsatisfiable, including on an empty file
    assert_eq!(
        parse_range_header("bytes=10-", 10),
        RangeOutcome::Unsatisfiable
    );
    assert_eq!(
        parse_range_header("bytes=0-", 0),
        RangeOutcome::Unsatisfiable
    );
}

#[test]
fn preview_kind_and_media_type_follow_the_frozen_extension_allowlist() {
    assert_eq!(
        classify_extension("notes.md"),
        Some(FilePreviewKind::Markdown)
    );
    assert_eq!(
        classify_extension("NOTES.MARKDOWN"),
        Some(FilePreviewKind::Markdown)
    );
    assert_eq!(classify_extension("a.png"), Some(FilePreviewKind::Image));
    assert_eq!(classify_extension("a.jpeg"), Some(FilePreviewKind::Image));
    assert_eq!(classify_extension("a.webp"), Some(FilePreviewKind::Image));
    assert_eq!(classify_extension("a.mp4"), Some(FilePreviewKind::Video));
    assert_eq!(classify_extension("a.mov"), Some(FilePreviewKind::Video));
    assert_eq!(classify_extension("a.mp3"), Some(FilePreviewKind::Audio));
    assert_eq!(classify_extension("a.wav"), Some(FilePreviewKind::Audio));
    assert_eq!(classify_extension("a.pdf"), Some(FilePreviewKind::Pdf));
    assert_eq!(classify_extension("a.bmp"), Some(FilePreviewKind::Image));
    assert_eq!(classify_extension("a.ico"), Some(FilePreviewKind::Image));
    // SVG is an image element, not an active document.
    assert_eq!(classify_extension("a.svg"), Some(FilePreviewKind::Image));
    // Active documents get their own kind; they render in a sandboxed frame.
    assert_eq!(classify_extension("a.html"), Some(FilePreviewKind::Html));
    assert_eq!(classify_extension("a.htm"), Some(FilePreviewKind::Html));
    assert_eq!(classify_extension("A.XHTML"), Some(FilePreviewKind::Html));
    assert_eq!(classify_extension("a.rs"), Some(FilePreviewKind::Text));
    // containers the webview cannot decode stay refused
    assert_eq!(classify_extension("a.heic"), None);
    assert_eq!(classify_extension("a.avif"), None);
    assert_eq!(classify_extension("a.zip"), None);
    assert_eq!(video_media_type("a.mov"), Some("video/quicktime"));
    assert_eq!(audio_media_type("a.mp3"), Some("audio/mpeg"));
    assert_eq!(video_media_type("a.webm"), Some("video/webm"));
    assert_eq!(video_media_type("a.mkv"), None);
}

#[test]
fn image_dimensions_come_from_real_signatures_not_extensions() {
    assert_eq!(
        image_signature(&png_bytes(7, 5)),
        Some(ImageSignature {
            media_type: "image/png",
            width: 7,
            height: 5
        })
    );
    assert_eq!(
        image_signature(&gif_bytes(12, 9)),
        Some(ImageSignature {
            media_type: "image/gif",
            width: 12,
            height: 9
        })
    );
    assert_eq!(
        image_signature(&webp_vp8x_bytes(640, 480)),
        Some(ImageSignature {
            media_type: "image/webp",
            width: 640,
            height: 480
        })
    );
    assert_eq!(
        image_signature(&jpeg_bytes(300, 200)),
        Some(ImageSignature {
            media_type: "image/jpeg",
            width: 300,
            height: 200
        })
    );
    assert_eq!(image_signature(b"not an image at all"), None);
    // a PNG renamed to .jpg is still a PNG; the signature decides the MIME
    let mut truncated = png_bytes(4, 4);
    truncated.truncate(10);
    assert_eq!(image_signature(&truncated), None);
}

#[test]
fn text_decoder_is_strict_and_bom_aware() {
    let (text, encoding) = decode_text("안녕\r\nhello".as_bytes()).expect("utf-8 decodes");
    assert_eq!(text, "안녕\r\nhello");
    assert_eq!(encoding, FilePreviewEncoding::Utf8);

    let mut utf16le = vec![0xFF, 0xFE];
    for unit in "가A".encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    let (text, encoding) = decode_text(&utf16le).expect("utf-16le decodes");
    assert_eq!(text, "가A");
    assert_eq!(encoding, FilePreviewEncoding::Utf16Le);

    let mut utf16be = vec![0xFE, 0xFF];
    for unit in "가A".encode_utf16() {
        utf16be.extend_from_slice(&unit.to_be_bytes());
    }
    let (text, encoding) = decode_text(&utf16be).expect("utf-16be decodes");
    assert_eq!(text, "가A");
    assert_eq!(encoding, FilePreviewEncoding::Utf16Be);

    // UTF-8 BOM is consumed, not rendered
    let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
    bom_utf8.extend_from_slice(b"hi");
    assert_eq!(decode_text(&bom_utf8).expect("bom utf-8").0, "hi");

    // latin-1 / malformed bytes are refused, never lossily decoded
    assert!(decode_text(&[0x68, 0xE9, 0x6C]).is_none());
    // NUL-bearing binary is refused
    assert!(decode_text(b"he\0llo").is_none());
    // odd-length UTF-16 payload is refused
    assert!(decode_text(&[0xFF, 0xFE, 0x41]).is_none());
}

#[test]
fn line_counting_ignores_a_single_trailing_newline() {
    assert_eq!(count_lines(""), 0);
    assert_eq!(count_lines("a"), 1);
    assert_eq!(count_lines("a\n"), 1);
    assert_eq!(count_lines("a\nb"), 2);
    assert_eq!(count_lines("a\r\nb\r\n"), 2);
    assert_eq!(count_lines("\n\n"), 2);
}

#[test]
fn caret_target_is_one_based_and_clamped_to_unicode_scalars() {
    let document = "가나다\nsecond line\n";
    assert_eq!(
        clamp_target(document, Some(2), Some(3)),
        Some(FilePreviewTarget {
            line: 2,
            col: Some(3)
        })
    );
    // line past EOF clamps to the last line
    assert_eq!(
        clamp_target(document, Some(99), None),
        Some(FilePreviewTarget { line: 2, col: None })
    );
    // column counts scalars, not bytes: "가나다" is 3 scalars, so col clamps to 4
    assert_eq!(
        clamp_target(document, Some(1), Some(50)),
        Some(FilePreviewTarget {
            line: 1,
            col: Some(4)
        })
    );
    // zero/absent inputs
    assert_eq!(
        clamp_target(document, Some(0), Some(0)),
        Some(FilePreviewTarget {
            line: 1,
            col: Some(1)
        })
    );
    assert_eq!(clamp_target(document, None, Some(4)), None);
    assert_eq!(
        clamp_target("", Some(3), Some(3)),
        Some(FilePreviewTarget {
            line: 1,
            col: Some(1)
        })
    );
}

#[test]
fn only_desktop_app_windows_may_hold_capabilities() {
    assert!(ensure_trusted_window("main").is_ok());
    assert!(ensure_trusted_window("ws-test").is_ok());
    for untrusted in ["browser-6f1c", "preview-child", "", "MAIN"] {
        let error = ensure_trusted_window(untrusted).expect_err("untrusted webview refused");
        assert_eq!(reason_of(&error), "PermissionDenied");
    }
}

#[test]
fn allowed_origins_never_include_a_wildcard() {
    assert!(is_allowed_origin("http://127.0.0.1:5173"));
    assert!(is_allowed_origin("http://localhost:5173"));
    assert!(is_allowed_origin("tauri://localhost"));
    assert!(is_allowed_origin("http://tauri.localhost"));
    for denied in [
        "*",
        "null",
        "http://evil.test",
        "https://127.0.0.1:5173",
        "http://127.0.0.1",
    ] {
        assert!(!is_allowed_origin(denied), "{denied} must be refused");
    }
}

// ---------------------------------------------------------------- open rules

#[tokio::test]
async fn open_decodes_bounded_text_without_a_media_capability() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "notes.txt", "안녕하세요\nsecond\n".as_bytes());
    let service = service().await;

    let payload = service
        .open(FilePreviewOpenRequest {
            line: Some(2),
            col: Some(3),
            ..request(dir.path(), "notes.txt")
        })
        .await
        .expect("text payload");

    assert_eq!(payload.kind, FilePreviewKind::Text);
    assert_eq!(payload.display_name, "notes.txt");
    assert_eq!(payload.byte_length, "안녕하세요\nsecond\n".len() as u64);
    assert_eq!(payload.encoding, Some(FilePreviewEncoding::Utf8));
    assert_eq!(payload.text.as_deref(), Some("안녕하세요\nsecond\n"));
    assert_eq!(payload.line_count, Some(2));
    assert_eq!(
        payload.target,
        Some(FilePreviewTarget {
            line: 2,
            col: Some(3)
        })
    );
    assert_eq!(payload.media_url, None);
    assert_eq!(payload.media_type, None);
    assert_eq!(payload.handle.len(), 64);
    assert!(payload
        .handle
        .chars()
        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    // the opaque handle leaks no filesystem path
    assert!(!payload.handle.contains("notes"));
}

#[tokio::test]
async fn open_renders_html_source_without_a_media_capability() {
    let dir = TempDir::new().expect("tempdir");
    let page = "<!doctype html><h1>hi</h1>\n<script>1+1</script>\n";
    write_file(dir.path(), "index.html", page.as_bytes());
    let service = service().await;

    let payload = service
        .open(request(dir.path(), "index.html"))
        .await
        .expect("html payload");

    // The page travels as decoded source on the text fields, never through a
    // loopback capability URL: the webview renders it inside a sandboxed frame.
    assert_eq!(payload.kind, FilePreviewKind::Html);
    assert_eq!(payload.display_name, "index.html");
    assert_eq!(payload.byte_length, page.len() as u64);
    assert_eq!(payload.encoding, Some(FilePreviewEncoding::Utf8));
    assert_eq!(payload.text.as_deref(), Some(page));
    assert_eq!(payload.line_count, Some(2));
    assert_eq!(payload.media_url, None);
    assert_eq!(payload.media_type, None);
    // The handle carries no path, but the main window gets the canonical one back.
    let resolved = Path::new(payload.resolved_path.as_deref().expect("resolved path"));
    assert_eq!(
        resolved.file_name().and_then(|n| n.to_str()),
        Some("index.html")
    );
    assert!(resolved.is_absolute(), "{resolved:?}");
}

#[tokio::test]
async fn open_offloads_file_io_off_the_async_reactor() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.txt", b"hello");
    let service = service().await;

    // On a current-thread runtime a spawned task only runs when the current
    // task yields. If `open` read the file inline it would never yield.
    let observed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&observed);
    tokio::spawn(async move { flag.store(true, Ordering::SeqCst) });
    service
        .open(request(dir.path(), "a.txt"))
        .await
        .expect("payload");
    assert!(
        observed.load(Ordering::SeqCst),
        "open must await a blocking-pool task instead of reading on the reactor"
    );
}

#[tokio::test]
async fn open_refuses_non_regular_and_missing_paths() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::create_dir(dir.path().join("subdir")).expect("mkdir");
    let service = service().await;

    let missing = service
        .open(request(dir.path(), "nope.txt"))
        .await
        .expect_err("missing");
    assert_eq!(reason_of(&missing), "MissingFile");

    let directory = service
        .open(request(dir.path(), "subdir"))
        .await
        .expect_err("directory");
    assert_eq!(reason_of(&directory), "NotRegularFile");

    #[cfg(unix)]
    {
        let fifo = dir.path().join("pipe.txt");
        let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("cstring");
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "mkfifo");
        let error = service
            .open(request(dir.path(), "pipe.txt"))
            .await
            .expect_err("fifo");
        assert_eq!(reason_of(&error), "NotRegularFile");

        let device = service
            .open(request(dir.path(), "/dev/zero"))
            .await
            .expect_err("device");
        assert_eq!(reason_of(&device), "NotRegularFile");
    }
}

#[tokio::test]
async fn open_refuses_remote_specs_urls_and_nul_bytes() {
    let dir = TempDir::new().expect("tempdir");
    let service = service().await;

    for token in [
        "https://example.test/a.txt",
        "user@host:/etc/passwd",
        "ssh://box/a.txt",
    ] {
        let error = service
            .open(request(dir.path(), token))
            .await
            .expect_err("remote refused");
        assert_eq!(reason_of(&error), "RemoteUnsupported", "token {token}");
    }
    let nul = service
        .open(request(dir.path(), "a\0b.txt"))
        .await
        .expect_err("nul refused");
    assert_eq!(nul.code, IpcErrorCode::InvalidArgument);
}

#[tokio::test]
async fn text_bounds_report_too_large_without_truncating() {
    let dir = TempDir::new().expect("tempdir");
    let oversized = vec![b'a'; limits::TEXT_MAX_BYTES as usize + 1];
    write_file(dir.path(), "big.txt", &oversized);
    let mut many_lines = "x\n".repeat(limits::MAX_RENDERED_LINES);
    many_lines.push('x');
    write_file(dir.path(), "lines.txt", many_lines.as_bytes());
    write_file(
        dir.path(),
        "edge.txt",
        "x\n".repeat(limits::MAX_RENDERED_LINES).as_bytes(),
    );
    let service = service().await;

    let big = service
        .open(request(dir.path(), "big.txt"))
        .await
        .expect_err("2 MiB + 1");
    assert_eq!(reason_of(&big), "TooLarge");
    let details = big.details.as_ref().expect("machine details");
    assert_eq!(
        details.get("byteLength").and_then(|v| v.as_u64()),
        Some(limits::TEXT_MAX_BYTES + 1)
    );
    assert_eq!(
        details.get("limit").and_then(|v| v.as_u64()),
        Some(limits::TEXT_MAX_BYTES)
    );

    let lines = service
        .open(request(dir.path(), "lines.txt"))
        .await
        .expect_err("50_001 lines");
    assert_eq!(reason_of(&lines), "TooLarge");

    let edge = service
        .open(request(dir.path(), "edge.txt"))
        .await
        .expect("exactly 50_000 lines");
    assert_eq!(edge.line_count, Some(limits::MAX_RENDERED_LINES));
}

#[tokio::test]
async fn undecodable_text_reports_unsupported_encoding() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "latin.txt", &[0x68, 0xE9, 0x6C, 0x6C, 0x6F]);
    write_file(dir.path(), "binary.txt", &[0x00, 0x01, 0x02, 0x03]);
    let service = service().await;

    for name in ["latin.txt", "binary.txt"] {
        let error = service
            .open(request(dir.path(), name))
            .await
            .expect_err("undecodable");
        assert_eq!(reason_of(&error), "UnsupportedEncoding", "{name}");
    }
}

#[tokio::test]
async fn image_open_checks_signature_and_pixel_bounds_before_the_client_decodes() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "ok.png", &png_bytes(6, 4));
    write_file(dir.path(), "lying.png", b"GIF87 no wait");
    write_file(dir.path(), "huge.png", &png_bytes(10_000, 4_001));
    let service = service().await;

    let payload = service
        .open(request(dir.path(), "ok.png"))
        .await
        .expect("png payload");
    assert_eq!(payload.kind, FilePreviewKind::Image);
    assert_eq!(payload.media_type.as_deref(), Some("image/png"));
    assert_eq!(payload.text, None);
    assert_eq!(payload.encoding, None);
    let url = payload.media_url.clone().expect("capability url");
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    assert!(url.ends_with(&payload.handle), "{url}");
    assert!(
        !url.contains("ok.png"),
        "capability url must not expose the path: {url}"
    );

    let lying = service
        .open(request(dir.path(), "lying.png"))
        .await
        .expect_err("bad signature");
    assert_eq!(reason_of(&lying), "UnsupportedFormat");

    let huge = service
        .open(request(dir.path(), "huge.png"))
        .await
        .expect_err("40 megapixels");
    assert_eq!(reason_of(&huge), "TooLarge");
    assert_eq!(
        huge.details
            .as_ref()
            .and_then(|d| d.get("limit"))
            .and_then(|v| v.as_u64()),
        Some(limits::IMAGE_MAX_PIXELS)
    );
}

#[tokio::test]
async fn video_open_exposes_a_streaming_capability_not_a_body() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "clip.mp4", &mp4_bytes(4096));
    write_file(dir.path(), "clip.mkv", &mp4_bytes(64));
    let service = service().await;

    let payload = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("video payload");
    assert_eq!(payload.kind, FilePreviewKind::Video);
    assert_eq!(payload.media_type.as_deref(), Some("video/mp4"));
    assert_eq!(payload.byte_length, 4096);
    assert_eq!(payload.text, None);
    assert!(payload.media_url.is_some());

    let unknown = service
        .open(request(dir.path(), "clip.mkv"))
        .await
        .expect_err("unknown container");
    assert_eq!(reason_of(&unknown), "UnsupportedFormat");
}

#[tokio::test]
async fn distinct_owners_keep_capabilities_until_their_own_close() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.png", &png_bytes(2, 2));
    write_file(dir.path(), "b.png", &png_bytes(2, 2));
    let service = service().await;
    let client = http();

    let first = service
        .open(request_owned(dir.path(), "a.png", "tab-a"))
        .await
        .expect("a");
    let second = service
        .open(request_owned(dir.path(), "b.png", "tab-b"))
        .await
        .expect("b");
    assert_ne!(first.handle, second.handle);

    let first_live = client
        .get(first.media_url.clone().unwrap())
        .send()
        .await
        .expect("request a");
    assert_eq!(first_live.status(), reqwest::StatusCode::OK);
    let second_live = client
        .get(second.media_url.clone().unwrap())
        .send()
        .await
        .expect("request b");
    assert_eq!(second_live.status(), reqwest::StatusCode::OK);

    service.close(WINDOW, &first.handle);
    let closed = client
        .get(first.media_url.clone().unwrap())
        .send()
        .await
        .expect("request closed a");
    assert_eq!(closed.status(), reqwest::StatusCode::NOT_FOUND);
    let still_live = client
        .get(second.media_url.clone().unwrap())
        .send()
        .await
        .expect("request live b");
    assert_eq!(still_live.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn opening_b_revokes_a_for_the_same_window() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.png", &png_bytes(2, 2));
    write_file(dir.path(), "b.png", &png_bytes(2, 2));
    let service = service().await;
    let client = http();

    let first = service.open(request(dir.path(), "a.png")).await.expect("a");
    let second = service.open(request(dir.path(), "b.png")).await.expect("b");
    assert_ne!(first.handle, second.handle);

    let stale = client
        .get(first.media_url.clone().unwrap())
        .send()
        .await
        .expect("request a");
    assert_eq!(stale.status(), reqwest::StatusCode::NOT_FOUND);
    let live = client
        .get(second.media_url.clone().unwrap())
        .send()
        .await
        .expect("request b");
    assert_eq!(live.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn close_is_idempotent_and_scoped_to_the_owning_window() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.png", &png_bytes(2, 2));
    let service = service().await;
    let client = http();
    let payload = service
        .open(request(dir.path(), "a.png"))
        .await
        .expect("payload");
    let url = payload.media_url.clone().unwrap();

    // another window cannot revoke this window's capability
    service.close("browser-6f1c", &payload.handle);
    assert_eq!(
        client.get(&url).send().await.expect("still live").status(),
        reqwest::StatusCode::OK
    );

    service.close(WINDOW, &payload.handle);
    service.close(WINDOW, &payload.handle);
    service.close(WINDOW, "deadbeef");
    assert_eq!(
        client.get(&url).send().await.expect("revoked").status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn destroying_a_window_revokes_every_capability_it_owns() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "doc.md", b"![x](img.png)\n");
    let service = service().await;

    let parent = service
        .open(request(dir.path(), "doc.md"))
        .await
        .expect("markdown");
    service.close_window(WINDOW);
    let error = service
        .open_child_document(WINDOW, &parent.handle, "doc.md")
        .await
        .expect_err("revoked with its window");
    assert_eq!(reason_of(&error), "ExpiredHandle");
}

// ------------------------------------------------- retained descriptor identity

#[cfg(unix)]
#[tokio::test]
async fn a_replaced_path_never_redirects_the_retained_handle() {
    let dir = TempDir::new().expect("tempdir");
    let real = write_file(dir.path(), "real.png", &png_bytes(2, 2));
    let secret = write_file(dir.path(), "secret.png", &png_bytes(9, 9));
    let link = dir.path().join("link.png");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    let service = service().await;
    let client = http();

    let payload = service
        .open(request(dir.path(), "link.png"))
        .await
        .expect("via symlink");
    let url = payload.media_url.clone().unwrap();
    let original = std::fs::read(&real).expect("original bytes");
    assert_eq!(payload.byte_length, original.len() as u64);

    // repoint the symlink and delete/replace the original name
    std::fs::remove_file(&link).expect("unlink");
    std::os::unix::fs::symlink(&secret, &link).expect("relink");
    std::fs::remove_file(&real).expect("remove original name");

    let response = client.get(&url).send().await.expect("still served");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        original.as_slice()
    );
}

#[tokio::test]
async fn truncating_the_open_inode_requires_an_explicit_reload() {
    let dir = TempDir::new().expect("tempdir");
    let path = write_file(dir.path(), "clip.mp4", &mp4_bytes(8192));
    let service = service().await;
    let client = http();
    let payload = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload");
    let url = payload.media_url.clone().unwrap();

    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open rw")
        .set_len(16)
        .expect("truncate");

    let response = client.get(&url).send().await.expect("changed");
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        response.headers().get("x-preview-reason").unwrap(),
        "FileChanged"
    );
}

// ------------------------------------------------------------ HTTP semantics

#[tokio::test]
async fn full_get_returns_the_exact_body_and_frozen_headers() {
    let dir = TempDir::new().expect("tempdir");
    let bytes = png_bytes(3, 3);
    write_file(dir.path(), "a.png", &bytes);
    let service = service().await;
    let payload = service
        .open(request(dir.path(), "a.png"))
        .await
        .expect("payload");
    let url = payload.media_url.clone().unwrap();

    let response = http().get(&url).send().await.expect("GET");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers.get("content-type").unwrap(), "image/png");
    assert_eq!(
        headers.get("content-length").unwrap(),
        bytes.len().to_string().as_str()
    );
    assert_eq!(headers.get("accept-ranges").unwrap(), "bytes");
    assert_eq!(headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert!(
        headers.get("access-control-allow-origin").is_none(),
        "no CORS header without Origin"
    );
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        bytes.as_slice()
    );
}

#[tokio::test]
async fn head_has_no_body_but_advertises_the_full_length() {
    let dir = TempDir::new().expect("tempdir");
    let bytes = png_bytes(3, 3);
    write_file(dir.path(), "a.png", &bytes);
    let service = service().await;
    let payload = service
        .open(request(dir.path(), "a.png"))
        .await
        .expect("payload");

    let response = http()
        .head(payload.media_url.clone().unwrap())
        .send()
        .await
        .expect("HEAD");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers().get("content-length").unwrap(),
        bytes.len().to_string().as_str()
    );
    assert_eq!(response.headers().get("accept-ranges").unwrap(), "bytes");
    assert!(response.bytes().await.expect("body").is_empty());
}

#[tokio::test]
async fn single_ranges_return_206_with_exact_bytes() {
    let dir = TempDir::new().expect("tempdir");
    let bytes = mp4_bytes(64);
    write_file(dir.path(), "clip.mp4", &bytes);
    let service = service().await;
    let client = http();
    let payload = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload");
    let url = payload.media_url.clone().unwrap();

    let response = client
        .get(&url)
        .header("Range", "bytes=2-5")
        .send()
        .await
        .expect("range");
    assert_eq!(response.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get("content-range").unwrap(),
        "bytes 2-5/64"
    );
    assert_eq!(response.headers().get("content-length").unwrap(), "4");
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        &bytes[2..=5]
    );

    let response = client
        .get(&url)
        .header("Range", "bytes=-3")
        .send()
        .await
        .expect("suffix");
    assert_eq!(response.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get("content-range").unwrap(),
        "bytes 61-63/64"
    );
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        &bytes[61..64]
    );

    let response = client
        .get(&url)
        .header("Range", "bytes=60-")
        .send()
        .await
        .expect("open end");
    assert_eq!(response.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get("content-range").unwrap(),
        "bytes 60-63/64"
    );
    assert_eq!(
        response.bytes().await.expect("body").as_ref(),
        &bytes[60..64]
    );

    // R11: HEAD ignores Range per RFC 9110 §14.2; returns 200 with full content-length
    let response = client
        .head(&url)
        .header("Range", "bytes=2-5")
        .send()
        .await
        .expect("range head");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers().get("content-length").unwrap(), "64");
    assert!(response.bytes().await.expect("body").is_empty());
}

#[tokio::test]
async fn unsatisfiable_and_multi_ranges_return_416_with_the_length() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "clip.mp4", &mp4_bytes(64));
    let service = service().await;
    let client = http();
    let url = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload")
        .media_url
        .unwrap();

    // R11: Unsatisfiable single ranges return 416
    for raw in ["bytes=64-70", "bytes=-0", "bytes=100-"] {
        let response = client
            .get(&url)
            .header("Range", raw)
            .send()
            .await
            .expect("range");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::RANGE_NOT_SATISFIABLE,
            "range {raw} must be 416"
        );
        assert_eq!(
            response.headers().get("content-range").unwrap(),
            "bytes */64"
        );
        assert!(response.bytes().await.expect("body").is_empty());
    }

    // R11: Unsupported multi-range and malformed units are ignored per RFC 9110 (200 with full body)
    for raw in ["bytes=0-1,4-5", "items=0-1", "bytes=xyz", "bytes=5-2"] {
        let response = client
            .get(&url)
            .header("Range", raw)
            .send()
            .await
            .expect("range");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::OK,
            "range {raw} must be ignored with 200"
        );
        assert_eq!(response.bytes().await.expect("body").len(), 64);
    }
}

#[tokio::test]
async fn a_zero_length_file_serves_an_empty_200_and_refuses_ranges() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "empty.mp4", b"");
    let service = service().await;
    let client = http();
    let payload = service
        .open(request(dir.path(), "empty.mp4"))
        .await
        .expect("payload");
    let url = payload.media_url.clone().unwrap();
    assert_eq!(payload.byte_length, 0);

    let response = client.get(&url).send().await.expect("GET");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(response.headers().get("content-length").unwrap(), "0");
    assert!(response.bytes().await.expect("body").is_empty());

    let response = client
        .get(&url)
        .header("Range", "bytes=0-")
        .send()
        .await
        .expect("range");
    assert_eq!(
        response.status(),
        reqwest::StatusCode::RANGE_NOT_SATISFIABLE
    );
    assert_eq!(
        response.headers().get("content-range").unwrap(),
        "bytes */0"
    );
}

#[tokio::test]
async fn host_and_origin_are_checked_and_cors_is_never_wildcarded() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.png", &png_bytes(2, 2));
    let service = service().await;
    let client = http();
    let url = service
        .open(request(dir.path(), "a.png"))
        .await
        .expect("payload")
        .media_url
        .unwrap();

    let forged = client
        .get(&url)
        .header("Host", "evil.test")
        .send()
        .await
        .expect("forged host");
    assert_eq!(forged.status(), reqwest::StatusCode::FORBIDDEN);

    let hostile = client
        .get(&url)
        .header("Origin", "http://evil.test")
        .send()
        .await
        .expect("hostile origin");
    assert_eq!(hostile.status(), reqwest::StatusCode::FORBIDDEN);

    let allowed = client
        .get(&url)
        .header("Origin", "http://127.0.0.1:5173")
        .send()
        .await
        .expect("desktop origin");
    assert_eq!(allowed.status(), reqwest::StatusCode::OK);
    assert_eq!(
        allowed
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "http://127.0.0.1:5173"
    );

    // media GET without an Origin header stays allowed (native <video>/<img>)
    let bare = client.get(&url).send().await.expect("no origin");
    assert_eq!(bare.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn only_get_and_head_are_routed_and_unknown_handles_404() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.png", &png_bytes(2, 2));
    let service = service().await;
    let client = http();
    let url = service
        .open(request(dir.path(), "a.png"))
        .await
        .expect("payload")
        .media_url
        .unwrap();

    for method in [
        reqwest::Method::POST,
        reqwest::Method::PUT,
        reqwest::Method::DELETE,
    ] {
        let response = client
            .request(method.clone(), &url)
            .send()
            .await
            .expect("method");
        assert_eq!(
            response.status(),
            reqwest::StatusCode::METHOD_NOT_ALLOWED,
            "{method}"
        );
    }
    let unknown = format!("{}/{}", service.origin(), "0".repeat(64));
    assert_eq!(
        client.get(&unknown).send().await.expect("unknown").status(),
        reqwest::StatusCode::NOT_FOUND
    );
    // no directory listing at the capability root
    assert_eq!(
        client
            .get(service.origin())
            .send()
            .await
            .expect("root")
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn concurrent_media_requests_are_capped_with_429() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.png", &png_bytes(2, 2));
    let service = service().await;
    let client = http();
    let url = service
        .open(request(dir.path(), "a.png"))
        .await
        .expect("payload")
        .media_url
        .unwrap();

    let gate = service.media_gate();
    let held = gate
        .try_acquire_many(limits::MAX_CONCURRENT_MEDIA_REQUESTS as u32)
        .expect("all permits available");
    let overloaded = client.get(&url).send().await.expect("overload");
    assert_eq!(overloaded.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    drop(held);
    assert_eq!(
        client.get(&url).send().await.expect("recovered").status(),
        reqwest::StatusCode::OK
    );
}

#[tokio::test]
async fn closing_mid_stream_stops_delivery_at_the_next_chunk() {
    use futures_util::StreamExt;

    let dir = TempDir::new().expect("tempdir");
    let total = limits::STREAM_CHUNK_BYTES * 128; // 8 MiB
    write_file(dir.path(), "clip.mp4", &mp4_bytes(total));
    let service = service().await;
    let payload = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload");

    let response = http()
        .get(payload.media_url.clone().unwrap())
        .send()
        .await
        .expect("GET");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let mut stream = response.bytes_stream();

    // subscribe to the first delivered chunk, then revoke: no sleeping
    let first = stream
        .next()
        .await
        .expect("first chunk")
        .expect("chunk bytes");
    assert!(!first.is_empty());
    service.close(WINDOW, &payload.handle);

    let mut delivered = first.len();
    let mut aborted = false;
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => delivered += bytes.len(),
            Err(_) => {
                aborted = true;
                break;
            }
        }
    }
    assert!(
        delivered < total,
        "delivery must stop early, got {delivered} of {total}"
    );
    assert!(
        aborted,
        "an incomplete body must surface as a transport error, not a silent success"
    );
    // the permit is released, so the service keeps serving other work
    assert_eq!(
        service.media_gate().available_permits(),
        limits::MAX_CONCURRENT_MEDIA_REQUESTS
    );
}

// --------------------------------------------------- Markdown child boundary

#[tokio::test]
async fn markdown_document_links_navigate_only_inside_the_parent_boundary() {
    let dir = TempDir::new().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("docs/deep")).expect("mkdir");
    write_file(dir.path(), "docs/guide.md", b"[next](deep/next.md)\n");
    write_file(dir.path(), "docs/deep/next.md", "# next\n다음\n".as_bytes());
    write_file(dir.path(), "outside.md", b"# outside\n");
    let service = service().await;

    let parent = service
        .open(request(dir.path(), "docs/guide.md"))
        .await
        .expect("markdown");
    let navigated = service
        .open_child_document(WINDOW, &parent.handle, "deep/next.md")
        .await
        .expect("contained document");
    assert_eq!(navigated.kind, FilePreviewKind::Markdown);
    assert_eq!(navigated.display_name, "next.md");
    assert_eq!(navigated.text.as_deref(), Some("# next\n다음\n"));
    assert_ne!(navigated.handle, parent.handle);

    // the navigated document becomes the window's main handle and revokes the parent
    let stale = service
        .open_child_document(WINDOW, &parent.handle, "deep/next.md")
        .await
        .expect_err("old parent revoked");
    assert_eq!(reason_of(&stale), "ExpiredHandle");

    // and its own children resolve under the NEW document directory
    service
        .open_child_document(WINDOW, &navigated.handle, "../guide.md")
        .await
        .expect_err("traversal above the new document directory is refused");

    for escape in ["../../outside.md", "/etc/hosts"] {
        let error = service
            .open_child_document(WINDOW, &navigated.handle, escape)
            .await
            .expect_err("escape refused");
        assert_eq!(reason_of(&error), "PermissionDenied", "{escape}");
    }
}

#[tokio::test]
async fn expired_handles_report_the_machine_reason() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "docs.md", b"# d\n");
    let service = service().await;
    let parent = service
        .open(request(dir.path(), "docs.md"))
        .await
        .expect("markdown");
    service.close(WINDOW, &parent.handle);

    let error = service
        .open_child_document(WINDOW, &parent.handle, "other.md")
        .await
        .expect_err("revoked parent");
    assert_eq!(reason_of(&error), "ExpiredHandle");
    assert_eq!(error.code, IpcErrorCode::InvalidArgument);
}

#[tokio::test]
async fn change_polls_keep_an_on_screen_preview_leased() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "notes.txt", b"hello\n");
    let service = service().await;
    let opened = service
        .open(request(dir.path(), "notes.txt"))
        .await
        .expect("text preview");
    // Text never fetches its capability URL, so only the change poll can renew
    // the lease. Mark the stamp with a sentinel no real clock reading reaches.
    let stamp = |service: &FilePreviewService| {
        service
            .registry
            .lock()
            .handles
            .get(&opened.handle)
            .expect("registered")
            .last_access_ms
            .load(Ordering::Relaxed)
    };
    const UNTOUCHED: u64 = u64::MAX;
    service
        .registry
        .lock()
        .handles
        .get(&opened.handle)
        .expect("registered")
        .last_access_ms
        .store(UNTOUCHED, Ordering::Relaxed);
    assert!(!service.changed(WINDOW, &opened.handle).await.expect("poll"));
    assert_ne!(
        stamp(&service),
        UNTOUCHED,
        "a change poll must renew the idle lease"
    );
}

#[tokio::test]
async fn a_refused_session_resolution_maps_to_remote_unsupported() {
    let refusal = IpcError::new(
        IpcErrorCode::Unsupported,
        "refusing to open a remote path on this machine (paired-host session)",
    );
    assert_eq!(reason_of(&map_session_error(refusal)), "RemoteUnsupported");

    let missing = IpcError::new(IpcErrorCode::SessionNotFound, "session not found");
    let mapped = map_session_error(missing);
    assert_eq!(mapped.code, IpcErrorCode::SessionNotFound);
}

#[tokio::test]
async fn concurrent_disjoint_ranges_on_same_document_stream_exact_bytes() {
    let dir = TempDir::new().expect("tempdir");
    let bytes = mp4_bytes(1024);
    write_file(dir.path(), "stream.mp4", &bytes);
    let service = service().await;
    let client = http();
    let payload = service
        .open(request(dir.path(), "stream.mp4"))
        .await
        .expect("payload");
    let url = payload.media_url.clone().unwrap();

    // R2: fire multiple concurrent disjoint range requests on the same capability
    let req1 = client.get(&url).header("Range", "bytes=100-199").send();
    let req2 = client.get(&url).header("Range", "bytes=300-399").send();
    let req3 = client.get(&url).header("Range", "bytes=500-599").send();

    let (res1, res2, res3) = tokio::join!(req1, req2, req3);
    let (b1, b2, b3) = tokio::join!(
        res1.unwrap().bytes(),
        res2.unwrap().bytes(),
        res3.unwrap().bytes()
    );

    assert_eq!(b1.unwrap().as_ref(), &bytes[100..=199]);
    assert_eq!(b2.unwrap().as_ref(), &bytes[300..=399]);
    assert_eq!(b3.unwrap().as_ref(), &bytes[500..=599]);
}

#[tokio::test]
async fn late_open_completion_does_not_revoke_newer_preview() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "first.txt", b"first doc");
    write_file(dir.path(), "second.txt", b"second doc");
    let service = service().await;

    // R3: simulate out-of-order open completion by taking epoch 1, then
    // opening and registering doc 2 (epoch 2), then attempting to register doc 1
    // with stale epoch 1.
    let epoch1 = service.begin_main_open(PRIMARY_WINDOW_LABEL);
    assert_eq!(epoch1, 1);

    // Document 2 opens and finishes at epoch 2
    let doc2 = service
        .open(request(dir.path(), "second.txt"))
        .await
        .expect("doc 2 opens");
    assert_eq!(doc2.display_name, "second.txt");

    // Attempt to register doc 1 with stale epoch 1
    let opened1 = open_blocking_path(&dir.path().join("first.txt"), None, None).unwrap();
    let err = service
        .register_main(PRIMARY_WINDOW_LABEL, opened1, epoch1)
        .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::InvalidArgument);

    // Doc 2's handle is STILL valid and not revoked by stale doc 1
    let reg = service.registry.lock();
    assert_eq!(
        reg.windows
            .get(PRIMARY_WINDOW_LABEL)
            .unwrap()
            .main
            .as_deref(),
        Some(doc2.handle.as_str())
    );
    assert!(reg.handles.contains_key(&doc2.handle));
}

#[tokio::test]
async fn image_exceeding_per_axis_bound_is_rejected() {
    let dir = TempDir::new().expect("tempdir");
    // Craft a valid PNG IHDR with width = 20,000 (> 16,384) but height = 100 (total pixels 2M < 40M)
    let mut png = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
        0x00, 0x00, 0x00, 0x0D, // IHDR length
        b'I', b'H', b'D', b'R', // IHDR
        0x00, 0x00, 0x4E, 0x20, // width: 20,000 (> 16384)
        0x00, 0x00, 0x00, 0x64, // height: 100
        0x08, 0x06, 0x00, 0x00, 0x00, // 8-bit RGBA
        0x00, 0x00, 0x00, 0x00, // CRC placeholder
    ];
    png.resize(128, 0);
    write_file(dir.path(), "wide.png", &png);

    let service = service().await;
    let err = service
        .open(request(dir.path(), "wide.png"))
        .await
        .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::Unsupported);
    assert_eq!(err.details.unwrap()["reason"], "TooLarge");
}

#[test]
fn resolve_preview_target_relative_and_canonical() {
    let dir = TempDir::new().expect("tempdir");
    let file_path = write_file(dir.path(), "nested/doc.txt", b"hello world");
    let resolved = resolve_preview_target("nested/doc.txt", Some(dir.path()), None);

    assert!(resolved.exists);
    assert!(!resolved.is_directory);
    let canonical_expected = std::fs::canonicalize(&file_path).unwrap();
    assert_eq!(resolved.resolved_path, canonical_expected.to_string_lossy());

    let sub = dir.path().join("subdir");
    std::fs::create_dir_all(&sub).expect("create dir");
    let resolved_dir = resolve_preview_target("subdir", Some(dir.path()), None);
    assert!(resolved_dir.exists);
    assert!(resolved_dir.is_directory);
    let canonical_dir = std::fs::canonicalize(&sub).unwrap();
    assert_eq!(resolved_dir.resolved_path, canonical_dir.to_string_lossy());

    let resolved_missing = resolve_preview_target("nonexistent.txt", Some(dir.path()), None);
    assert!(!resolved_missing.exists);
    assert!(!resolved_missing.is_directory);
    assert_eq!(
        resolved_missing.resolved_path,
        dir.path().join("nonexistent.txt").to_string_lossy()
    );
}

#[test]
fn file_changed_since_evaluates_changes_and_deletion() {
    let dir = TempDir::new().expect("tempdir");
    let path = write_file(dir.path(), "change_target.txt", b"initial content");

    let meta = std::fs::metadata(&path).expect("metadata");
    let initial_len = meta.len();
    let initial_mod = meta.modified().ok();

    // 1. Unchanged file -> false
    assert!(!file_changed_since(&path, initial_len, initial_mod));

    // 2. Length differs -> true
    assert!(file_changed_since(&path, initial_len + 10, initial_mod));

    // 3. Append bytes -> true
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open append");
        file.write_all(b" more data").expect("append data");
    }
    assert!(file_changed_since(&path, initial_len, initial_mod));

    // 4. Deletion -> true
    std::fs::remove_file(&path).expect("remove file");
    assert!(file_changed_since(&path, initial_len, initial_mod));
}

#[test]
fn is_binary_plist_identifies_signature() {
    assert!(is_binary_plist(b"bplist00"));
    assert!(is_binary_plist(b"bplist00\x00\x01\x02\x03\x04"));
    assert!(!is_binary_plist(b"bplist0"));
    assert!(!is_binary_plist(b""));
    assert!(!is_binary_plist(b"hello world"));
    assert!(!is_binary_plist(b"%PDF-1.7"));
    assert!(!is_binary_plist(
        b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>"
    ));
}

#[test]
fn sniff_kind_identifies_image_and_pdf_signatures() {
    let png = png_bytes(16, 16);
    assert_eq!(sniff_kind(&png), Some(FilePreviewKind::Image));

    let png_header = [
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x06, 0x00, 0x00, 0x00,
    ];
    assert_eq!(sniff_kind(&png_header), Some(FilePreviewKind::Image));

    assert_eq!(sniff_kind(b"%PDF-1.7\n%obj\n"), Some(FilePreviewKind::Pdf));
    assert_eq!(sniff_kind(b"%PDF-1.4"), Some(FilePreviewKind::Pdf));

    assert_eq!(sniff_kind(b"plain text content"), None);
    assert_eq!(sniff_kind(b"bplist00\x00\x01"), None);
    assert_eq!(sniff_kind(b""), None);
}

#[tokio::test]
async fn unknown_extension_reclassifies_image_and_pdf_and_rejects_binary_plist() {
    let dir = TempDir::new().expect("tempdir");
    let service = service().await;

    // 1. Unknown extension with PNG content -> Image
    let _png_path = write_file(dir.path(), "image_no_ext", &png_bytes(16, 16));
    let payload = service
        .open(request(dir.path(), "image_no_ext"))
        .await
        .expect("open image without extension");
    assert_eq!(payload.kind, FilePreviewKind::Image);
    assert_eq!(payload.media_type.as_deref(), Some("image/png"));

    // 2. Unknown extension with PDF content -> Pdf
    let pdf_bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n";
    let _pdf_path = write_file(dir.path(), "document_no_ext", pdf_bytes);
    let payload = service
        .open(request(dir.path(), "document_no_ext"))
        .await
        .expect("open pdf without extension");
    assert_eq!(payload.kind, FilePreviewKind::Pdf);
    assert_eq!(payload.media_type.as_deref(), Some("application/pdf"));

    // 3. Unknown extension with binary property list -> UnsupportedFormat
    let bplist_bytes = b"bplist00\x00\x01\x02\x03\x04\x05\x06\x07";
    let _bplist_path = write_file(dir.path(), "plist_no_ext", bplist_bytes);
    let err = service
        .open(request(dir.path(), "plist_no_ext"))
        .await
        .expect_err("binary plist must be refused");
    assert_eq!(err.code, IpcErrorCode::Unsupported);
    assert_eq!(reason_of(&err), "UnsupportedFormat");

    // 4. Fallback extension (e.g. .txt) with binary property list -> UnsupportedFormat
    let _bplist_txt = write_file(dir.path(), "fake.txt", bplist_bytes);
    let err = service
        .open(request(dir.path(), "fake.txt"))
        .await
        .expect_err("binary plist .txt must be refused");
    assert_eq!(err.code, IpcErrorCode::Unsupported);
    assert_eq!(reason_of(&err), "UnsupportedFormat");

    // 5. Unknown extension with plain text -> Text
    let _text_path = write_file(dir.path(), "plain_no_ext", b"hello plain text");
    let payload = service
        .open(request(dir.path(), "plain_no_ext"))
        .await
        .expect("open plain text without extension");
    assert_eq!(payload.kind, FilePreviewKind::Text);
    assert_eq!(payload.text.as_deref(), Some("hello plain text"));

    // 6. Explicit match arm (e.g. .md) is not reclassified by sniff_kind
    let _md_path = write_file(dir.path(), "test.md", b"%PDF-1.7\n# Markdown Heading\n");
    let payload = service
        .open(request(dir.path(), "test.md"))
        .await
        .expect("open explicit markdown file");
    assert_eq!(payload.kind, FilePreviewKind::Markdown);
}

// ------------------------------------------------------ review regressions

#[test]
fn sniffing_trusts_only_strong_magic_numbers() {
    // inline SVG in source, or text that happens to start with "BM", stays text
    assert_eq!(
        sniff_kind(b"export const Icon = () => <svg viewBox=\"0 0 1 1\" />;"),
        None
    );
    let mut bmw = b"BMW owners manual, chapter one........".to_vec();
    bmw.resize(64, b'.');
    assert_eq!(sniff_kind(&bmw), None);
    assert_eq!(sniff_kind(&gif_bytes(4, 4)), Some(FilePreviewKind::Image));
    assert_eq!(sniff_kind(&jpeg_bytes(4, 4)), Some(FilePreviewKind::Image));
}

#[test]
fn caret_column_uses_the_same_newlines_as_the_line_count() {
    assert_eq!(
        clamp_target("a\rbbbb\r", Some(2), Some(5)),
        Some(FilePreviewTarget {
            line: 2,
            col: Some(5)
        })
    );
    assert_eq!(
        clamp_target("x\r\nyy\r\nzzz", Some(3), Some(4)),
        Some(FilePreviewTarget {
            line: 3,
            col: Some(4)
        })
    );
}

#[test]
fn dev_server_origins_are_trusted_only_by_debug_builds() {
    assert_eq!(
        is_allowed_origin("http://localhost:5173"),
        cfg!(debug_assertions)
    );
    assert_eq!(
        is_allowed_origin("http://127.0.0.1:5173"),
        cfg!(debug_assertions)
    );
    assert!(is_allowed_origin("tauri://localhost"));
}

#[test]
fn not_a_directory_is_a_missing_file_not_a_permission_problem() {
    // The error the host OS really reports for a path that runs through a regular file
    // (`ENOTDIR` on Unix, `ERROR_PATH_NOT_FOUND` on Windows); a raw errno number means something
    // else on Windows, where 20 is `ERROR_BAD_UNIT`.
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("a.txt");
    std::fs::write(&file, b"x").unwrap();
    let through_file = file.join("x");
    let error = std::fs::File::open(&through_file).expect_err("a file is not a directory");
    assert_eq!(reason_of(&io_failure(&error, &through_file)), "MissingFile");
}

#[test]
fn verbatim_windows_prefixes_are_stripped_from_canonical_paths() {
    assert_eq!(
        strip_verbatim_prefix(PathBuf::from(r"\\?\C:\work\doc.md")),
        PathBuf::from(r"C:\work\doc.md")
    );
    assert_eq!(
        strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\a.md")),
        PathBuf::from(r"\\server\share\a.md")
    );
    assert_eq!(
        strip_verbatim_prefix(PathBuf::from("/usr/a.md")),
        PathBuf::from("/usr/a.md")
    );
}

#[test]
fn only_absolute_or_home_rooted_paths_skip_the_session_cwd() {
    assert!(!needs_session_cwd("/abs/file.txt"));
    assert!(!needs_session_cwd(" /abs/file.txt"));
    assert!(!needs_session_cwd("~/notes.md"));
    assert!(needs_session_cwd("~bob/notes.md"));
    assert!(needs_session_cwd("rel/notes.md"));
}

#[tokio::test]
async fn an_owner_less_relative_token_never_resolves_against_the_app_cwd() {
    let service = service().await;
    // cargo runs tests from the crate root, where Cargo.toml exists
    assert!(Path::new("Cargo.toml").is_file());
    let error = service
        .open(FilePreviewOpenRequest {
            window_label: WINDOW.to_string(),
            owner_id: String::new(),
            path: "Cargo.toml".to_string(),
            cwd: None,
            line: None,
            col: None,
        })
        .await
        .expect_err("relative without cwd");
    assert_eq!(reason_of(&error), "MissingFile");
}

#[tokio::test]
async fn failed_unique_owner_open_removes_the_empty_slot() {
    let dir = TempDir::new().expect("tempdir");
    let service = service().await;
    let mut input = request(dir.path(), "missing.txt");
    input.owner_id = "refresh-attempt".to_string();
    let slot = slot_key(&input.window_label, &input.owner_id);
    assert!(service.open(input).await.is_err());
    assert!(!service.registry.lock().windows.contains_key(&slot));
}

#[tokio::test]
async fn a_stalled_body_never_blocks_a_seek_on_the_same_document() {
    let dir = TempDir::new().expect("tempdir");
    let total = limits::STREAM_CHUNK_BYTES * 256; // 16 MiB: far beyond socket buffers
    let bytes = mp4_bytes(total);
    write_file(dir.path(), "clip.mp4", &bytes);
    let service = service().await;
    let url = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload")
        .media_url
        .unwrap();
    let client = http();
    // a player that buffered enough and stopped reading, connection kept open
    let stalled = client.get(&url).send().await.expect("first GET");
    assert_eq!(stalled.status(), reqwest::StatusCode::OK);
    let seek = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        client
            .get(&url)
            .header("Range", "bytes=1000-1999")
            .send()
            .await?
            .bytes()
            .await
    })
    .await
    .expect("a seek must not wait behind the stalled body")
    .expect("seek body");
    assert_eq!(seek.as_ref(), &bytes[1000..=1999]);
    drop(stalled);
}

#[tokio::test]
async fn revoking_releases_the_media_slot_of_a_back_pressured_body() {
    let dir = TempDir::new().expect("tempdir");
    write_file(
        dir.path(),
        "clip.mp4",
        &mp4_bytes(limits::STREAM_CHUNK_BYTES * 256),
    );
    let service = service().await;
    let payload = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload");
    let stalled = http()
        .get(payload.media_url.clone().unwrap())
        .send()
        .await
        .expect("GET");
    assert_eq!(
        service.media_gate().available_permits(),
        limits::MAX_CONCURRENT_MEDIA_REQUESTS - 1,
        "the unread body holds one slot"
    );
    service.close(WINDOW, &payload.handle);
    assert_eq!(
        service.media_gate().available_permits(),
        limits::MAX_CONCURRENT_MEDIA_REQUESTS,
        "closing must free the slot without waiting for the body to be polled"
    );
    drop(stalled);
}

#[tokio::test]
async fn streaming_renews_the_idle_lease() {
    use futures_util::StreamExt;

    let dir = TempDir::new().expect("tempdir");
    // large enough that the server is back-pressured long before the end
    write_file(
        dir.path(),
        "clip.mp4",
        &mp4_bytes(limits::STREAM_CHUNK_BYTES * 256),
    );
    let service = service().await;
    let payload = service
        .open(request(dir.path(), "clip.mp4"))
        .await
        .expect("payload");
    let response = http()
        .get(payload.media_url.clone().unwrap())
        .send()
        .await
        .expect("GET");
    let mut body = response.bytes_stream();
    body.next().await.expect("first chunk").expect("bytes");
    const UNTOUCHED: u64 = u64::MAX;
    let record = Arc::clone(
        service
            .registry
            .lock()
            .handles
            .get(&payload.handle)
            .expect("registered"),
    );
    record.last_access_ms.store(UNTOUCHED, Ordering::Relaxed);
    while let Some(chunk) = body.next().await {
        chunk.expect("chunk");
    }
    assert_ne!(
        record.last_access_ms.load(Ordering::Relaxed),
        UNTOUCHED,
        "every streamed chunk must renew the lease"
    );
}

#[tokio::test]
async fn closing_a_tab_drops_its_owner_slot() {
    let dir = TempDir::new().expect("tempdir");
    write_file(dir.path(), "a.txt", b"a\n");
    let service = service().await;
    let opened = service
        .open(request_owned(dir.path(), "a.txt", "tab-1"))
        .await
        .expect("open");
    service.close(WINDOW, &opened.handle);
    assert!(
        service.registry.lock().windows.is_empty(),
        "a closed tab must not leave a registry slot behind"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_fifo_never_blocks_the_open() {
    let dir = TempDir::new().expect("tempdir");
    let fifo = dir.path().join("pipe");
    let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("cstring");
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "mkfifo");
    let file = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        tokio::task::spawn_blocking(move || open_read_only(&fifo)),
    )
    .await
    .expect("opening a FIFO must not wait for a writer")
    .expect("join");
    assert!(file.is_ok());
}

#[cfg(unix)]
#[test]
fn a_path_swapped_after_resolution_is_refused() {
    let dir = TempDir::new().expect("tempdir");
    let resolved = write_file(dir.path(), "img.png", &png_bytes(2, 2));
    let resolved = std::fs::canonicalize(&resolved).expect("canonical");
    let outside = write_file(dir.path(), "secret.png", &png_bytes(2, 2));
    let held = std::fs::File::open(&resolved).expect("open");
    assert!(descriptor_still_at(&held, &resolved));
    // swap the checked path for a symlink to another file
    std::fs::remove_file(&resolved).expect("rm");
    std::os::unix::fs::symlink(&outside, &resolved).expect("symlink");
    let reopened = std::fs::File::open(&resolved).expect("open swapped");
    assert!(
        !descriptor_still_at(&reopened, &resolved),
        "a symlink swapped in after resolution must be refused"
    );
}

#[test]
fn missing_preview_service_is_a_typed_refusal_not_a_panic() {
    let error = require_preview_service::<u8>(None).unwrap_err();
    assert_eq!(error.code, IpcErrorCode::Unsupported);
    assert_eq!(
        error.details.as_ref().unwrap()["reason"],
        "previewServiceUnavailable"
    );
    assert_eq!(require_preview_service(Some(7)).unwrap(), 7);
}

struct FakeRemoteSource {
    size: u64,
    reads: std::sync::atomic::AtomicUsize,
    changed: std::sync::atomic::AtomicBool,
    closed: std::sync::atomic::AtomicBool,
}

impl FakeRemoteSource {
    fn new(size: u64) -> Self {
        Self {
            size,
            reads: std::sync::atomic::AtomicUsize::new(0),
            changed: std::sync::atomic::AtomicBool::new(false),
            closed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn byte_at(offset: u64) -> u8 {
        ((offset.wrapping_mul(31).wrapping_add(7)) & 0xFF) as u8
    }
}

impl RemotePreviewSource for FakeRemoteSource {
    fn read_range(&self, offset: u64, len: usize) -> RemoteReadFuture<'_> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let end = (offset + len as u64).min(self.size);
        let data: Vec<u8> = (offset..end).map(Self::byte_at).collect();
        Box::pin(async move { Ok(data) })
    }

    fn has_changed(&self) -> RemoteProbeFuture<'_> {
        let changed = self.changed.load(Ordering::SeqCst);
        Box::pin(async move { Ok(changed) })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn remote_stream_serves_large_video_ranges_caches_blocks_and_closes_on_revoke() {
    let service = service().await;
    let client = http();
    // 12 MiB video — well past the legacy 8 MiB whole-file ceiling.
    let size = 12 * 1024 * 1024u64;
    let source = Arc::new(FakeRemoteSource::new(size));
    let payload = service
        .open_remote(RemotePreviewOpenRequest {
            window_label: "main".into(),
            owner_id: "remote-video-tab".into(),
            remote_path: "/srv/recordings/demo.mp4".into(),
            byte_length: size,
            initial_bytes: Vec::new(),
            source: Arc::clone(&source) as Arc<dyn RemotePreviewSource>,
            line: None,
            col: None,
        })
        .await
        .expect("remote video should open without 8 MiB cap");

    assert_eq!(payload.kind, FilePreviewKind::Video);
    assert_eq!(payload.media_type.as_deref(), Some("video/mp4"));
    assert_eq!(payload.byte_length, size);
    assert_eq!(
        payload.resolved_path.as_deref(),
        Some("/srv/recordings/demo.mp4")
    );
    let url = payload.media_url.expect("capability media URL");

    // Range request near the end of the 12 MiB file (like MP4 moov atom lookup).
    let tail_start = size - 4096;
    let resp = client
        .get(&url)
        .header("Range", format!("bytes={tail_start}-"))
        .send()
        .await
        .expect("tail range");
    assert_eq!(resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    let body = resp.bytes().await.expect("tail bytes");
    assert_eq!(body.len(), 4096);
    assert_eq!(body[0], FakeRemoteSource::byte_at(tail_start));
    assert_eq!(body[4095], FakeRemoteSource::byte_at(size - 1));
    assert_eq!(source.reads.load(Ordering::SeqCst), 1);

    // Second Range request inside the SAME 256 KiB tail block must hit the block cache (0 new reads).
    let resp2 = client
        .get(&url)
        .header("Range", format!("bytes={}-{}", size - 1024, size - 1))
        .send()
        .await
        .expect("cached tail range");
    assert_eq!(resp2.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp2.bytes().await.unwrap().len(), 1024);
    assert_eq!(
        source.reads.load(Ordering::SeqCst),
        1,
        "overlapping range inside same 256 KiB block should hit LRU block cache"
    );

    // Remote change detection surfaces via FilePreviewService::changed.
    assert!(!service.changed("main", &payload.handle).await.unwrap());
    source.changed.store(true, Ordering::SeqCst);
    assert!(service.changed("main", &payload.handle).await.unwrap());

    // Closing revokes the handle and closes the remote source immediately.
    service.close("main", &payload.handle);
    assert!(source.closed.load(Ordering::SeqCst));
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn remote_oversize_text_fails_fast_without_reading_body() {
    let service = service().await;

    // Explicit text/markdown extension fails purely on metadata with zero remote reads.
    let explicit_source = Arc::new(FakeRemoteSource::new(10 * 1024 * 1024));
    let err = service
        .open_remote(RemotePreviewOpenRequest {
            window_label: "main".into(),
            owner_id: "remote-md-tab".into(),
            remote_path: "/repo/huge.md".into(),
            byte_length: 10 * 1024 * 1024,
            initial_bytes: Vec::new(),
            source: Arc::clone(&explicit_source) as Arc<dyn RemotePreviewSource>,
            line: None,
            col: None,
        })
        .await
        .unwrap_err();
    assert_eq!(
        err.details.as_ref().unwrap()["reason"],
        FilePreviewErrorReason::TooLarge.as_str()
    );
    assert_eq!(
        explicit_source.reads.load(Ordering::SeqCst),
        0,
        "explicit oversize markdown/text must fail on metadata without reading remote bytes"
    );
    assert!(explicit_source.closed.load(Ordering::SeqCst));

    // Unrecognized extension probes at most the single header block (so disguised videos still
    // sniff cleanly) and rejects oversize text without reading the 10 MiB body.
    let log_source = Arc::new(FakeRemoteSource::new(10 * 1024 * 1024));
    let log_err = service
        .open_remote(RemotePreviewOpenRequest {
            window_label: "main".into(),
            owner_id: "remote-log-tab".into(),
            remote_path: "/var/log/huge.log".into(),
            byte_length: 10 * 1024 * 1024,
            initial_bytes: Vec::new(),
            source: Arc::clone(&log_source) as Arc<dyn RemotePreviewSource>,
            line: None,
            col: None,
        })
        .await
        .unwrap_err();
    assert_eq!(
        log_err.details.as_ref().unwrap()["reason"],
        FilePreviewErrorReason::TooLarge.as_str()
    );
    assert!(
        log_source.reads.load(Ordering::SeqCst) <= 1,
        "oversize log must probe at most one header block, never the whole body"
    );
    assert!(log_source.closed.load(Ordering::SeqCst));
}

#[test]
fn sniff_media_kind_rejects_heic_avif_and_accepts_mp4_mov() {
    assert_eq!(
        sniff_media_kind(b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00"),
        Some((FilePreviewKind::Video, "video/mp4"))
    );
    assert_eq!(
        sniff_media_kind(b"\x00\x00\x00\x14ftypqt  \x20\x05\x03\x00"),
        Some((FilePreviewKind::Video, "video/quicktime"))
    );
    assert_eq!(
        sniff_media_kind(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"),
        None
    );
    assert_eq!(
        sniff_media_kind(b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00"),
        None
    );
    assert_eq!(
        sniff_media_kind(b"\x00\x00\x00\x18ftyp3gp4\x00\x00\x00\x00"),
        None
    );
}

#[tokio::test]
async fn remote_short_reads_and_change_invalidation_work_cleanly() {
    struct ShortReadRemoteSource {
        data: Vec<u8>,
        changed: AtomicBool,
    }
    impl RemotePreviewSource for ShortReadRemoteSource {
        fn read_range(&self, offset: u64, len: usize) -> RemoteReadFuture<'_> {
            Box::pin(async move {
                if self.changed.load(Ordering::SeqCst) {
                    return Err(RemoteReadError::Changed);
                }
                let start = (offset as usize).min(self.data.len());
                // Intentionally cap each read to 16 KiB to exercise short-read looping.
                let end = (start + len.min(16 * 1024)).min(self.data.len());
                Ok(self.data[start..end].to_vec())
            })
        }
        fn has_changed(&self) -> RemoteProbeFuture<'_> {
            Box::pin(async move { Ok(self.changed.load(Ordering::SeqCst)) })
        }
    }

    let service = service().await;
    let total = 300 * 1024usize;
    let data: Vec<u8> = (0..total).map(|i| (i % 239) as u8).collect();
    let source = Arc::new(ShortReadRemoteSource {
        data: data.clone(),
        changed: AtomicBool::new(false),
    });
    let payload = service
        .open_remote(RemotePreviewOpenRequest {
            window_label: "main".into(),
            owner_id: "remote-short-read".into(),
            remote_path: "/srv/clip.mp4".into(),
            byte_length: total as u64,
            initial_bytes: Vec::new(),
            source: Arc::clone(&source) as Arc<dyn RemotePreviewSource>,
            line: None,
            col: None,
        })
        .await
        .unwrap();
    let url = payload.media_url.clone().unwrap();
    let client = reqwest::Client::new();

    // Request offset 65536 inside block 0: short reads (16 KiB each) must loop cleanly.
    let resp = client
        .get(&url)
        .header(reqwest::header::RANGE, "bytes=65536-73727")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    assert_eq!(resp.bytes().await.unwrap().as_ref(), &data[65536..=73727]);

    // After marking remote changed and probing `changed()`, cached blocks must invalidate -> 409.
    source.changed.store(true, Ordering::SeqCst);
    assert!(service.changed("main", &payload.handle).await.unwrap());
    let stale_resp = client
        .get(&url)
        .header(reqwest::header::RANGE, "bytes=65536-73727")
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(
        stale_resp
            .headers()
            .get("x-preview-reason")
            .and_then(|v| v.to_str().ok()),
        Some(FilePreviewErrorReason::FileChanged.as_str())
    );
}
