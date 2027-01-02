//! Clipboard image extraction for panes whose shell runs on another machine.
//!
//! A local pane never needs this: Ferryx forwards the raw `0x16` paste chord and the agent
//! reads this machine's clipboard itself. An SSH pane's agent lives on the far side of the
//! connection, where that clipboard does not exist, so the image bytes have to travel with
//! the paste and land in a file the remote agent can open.
//!
//! Every platform reads its own clipboard behind [`read_clipboard_image`]. Linux shells out to the
//! session's own helper (`wl-paste` under Wayland, `xclip` under X11), so a host with neither
//! installed reports an empty clipboard rather than a broken paste.

use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::paste_storage::save_paste_file;
use ferryx_terminal_runtime::manual_ssh::{ManualSshProcess, CODE_CHANGED};

/// Upper bound on what one paste may push across the connection. Enforced by the caller so an
/// oversized clipboard reports why it was refused instead of looking like an empty clipboard.
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardImage {
    pub bytes: Vec<u8>,
    /// File extension without the dot. Agents route on it, so it must match the bytes.
    pub extension: &'static str,
}

impl ClipboardImage {
    pub fn new(bytes: Vec<u8>, extension: &'static str) -> Option<Self> {
        if bytes.is_empty() {
            return None;
        }
        Some(Self { bytes, extension })
    }
}

/// Names the format agents accept from the bytes themselves, so a payload is never labelled by
/// the type it was requested as.
pub fn sniff_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF8") {
        Some("gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// Extension agents accept for an image file copied from a file manager.
pub fn passthrough_image_extension(path: &std::path::Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("png"),
        "jpg" | "jpeg" => Some("jpg"),
        "gif" => Some("gif"),
        "webp" => Some("webp"),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
enum MacosRawPasteboard {
    /// Already in an agent-accepted format (PNG, JPEG, GIF, WebP); no transcoding needed.
    Direct(ClipboardImage),
    /// Raw non-passthrough pasteboard payloads (TIFF, HEIC, BMP, etc.) to transcode off-thread.
    TranscodeBytes(Vec<Vec<u8>>),
    /// A copied file URL (e.g. from Finder); file I/O and optional PNG transcoding run off-thread.
    FilePath(std::path::PathBuf),
}

/// Reads only raw pasteboard bytes / file URLs from `NSPasteboard` (sub-millisecond on the
/// AppKit main thread), deferring multi-megabyte `std::fs::read` and TIFF/HEIC->PNG transcoding
/// to a background worker via [`decode_macos_raw_pasteboard`].
#[cfg(target_os = "macos")]
fn read_macos_pasteboard_raw() -> Option<MacosRawPasteboard> {
    use objc2_app_kit::NSPasteboard;
    use objc2_foundation::NSString;

    let pasteboard = NSPasteboard::generalPasteboard();
    let data_for = |uti: &str| -> Option<Vec<u8>> {
        let ty = NSString::from_str(uti);
        pasteboard.dataForType(&ty).map(|data| data.to_vec())
    };

    // Screenshots and browser copies already carry a format agents accept; pass those through
    // untouched rather than round-tripping them through a decoder.
    for (uti, extension) in [
        ("public.png", "png"),
        ("public.jpeg", "jpg"),
        ("com.compuserve.gif", "gif"),
        ("org.webmproject.webp", "webp"),
    ] {
        if let Some(image) = data_for(uti).and_then(|bytes| ClipboardImage::new(bytes, extension)) {
            return Some(MacosRawPasteboard::Direct(image));
        }
    }

    // AppKit apps (Preview, Keynote) leave only TIFF behind, Photos leaves HEIC and Windows-origin
    // copies leave BMP; agents reject all of them. Collect raw payloads here so ImageIO decoding
    // and PNG re-encoding run off the main thread.
    let mut image_types: Vec<String> = [
        "public.tiff",
        "public.heic",
        "public.heif",
        "com.microsoft.bmp",
    ]
    .iter()
    .map(|uti| uti.to_string())
    .collect();
    if let Some(types) = pasteboard.types() {
        for ty in types.iter() {
            let ty = ty.to_string();
            let is_image = (ty.starts_with("public.") && ty.contains("image"))
                || ty.starts_with("com.adobe.")
                || ty.starts_with("public.jpeg-2000")
                || ty.starts_with("com.apple.icns");
            if is_image && !image_types.contains(&ty) {
                image_types.push(ty);
            }
        }
    }
    let mut raw_candidates = Vec::new();
    for uti in &image_types {
        if let Some(bytes) = data_for(uti) {
            if !bytes.is_empty() {
                raw_candidates.push(bytes);
            }
        }
    }
    if !raw_candidates.is_empty() {
        return Some(MacosRawPasteboard::TranscodeBytes(raw_candidates));
    }

    // Check if a file URL pointing to an image was copied (e.g. from Finder). Only extract the
    // path on the main thread; reading the file off disk runs on a background worker.
    let file_url_type = NSString::from_str("public.file-url");
    if let Some(text) = pasteboard.stringForType(&file_url_type) {
        if let Some(url) = objc2_foundation::NSURL::URLWithString(&text) {
            if let Some(path_str) = url.path() {
                return Some(MacosRawPasteboard::FilePath(std::path::PathBuf::from(
                    path_str.to_string(),
                )));
            }
        }
    }

    None
}

#[cfg(target_os = "macos")]
fn decode_macos_raw_pasteboard(raw: MacosRawPasteboard) -> Option<ClipboardImage> {
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
    use objc2_foundation::{NSData, NSDictionary};

    objc2::rc::autoreleasepool(|_| {
        // ImageIO decodes every still format AppKit apps publish (TIFF, HEIC, BMP, JPEG 2000...);
        // agents only accept a few, so the rest are re-encoded as PNG.
        let to_png = |bytes: &[u8]| -> Option<ClipboardImage> {
            let rep = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(bytes))?;
            // SAFETY: UB category: FFI boundary UB.
            // Runtime invariant: `rep` is a live NSBitmapImageRep decoded from pasteboard image
            // data and the property dictionary is a valid empty NSDictionary, which is what PNG
            // encoding accepts.
            let png = unsafe {
                rep.representationUsingType_properties(
                    NSBitmapImageFileType::PNG,
                    &NSDictionary::new(),
                )
            }?;
            ClipboardImage::new(png.to_vec(), "png")
        };

        match raw {
            MacosRawPasteboard::Direct(image) => Some(image),
            MacosRawPasteboard::TranscodeBytes(candidates) => {
                for bytes in candidates {
                    if let Some(image) = to_png(&bytes) {
                        return Some(image);
                    }
                }
                None
            }
            MacosRawPasteboard::FilePath(path_buf) => {
                let is_image_file =
                    path_buf
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "tif" | "tiff" | "heic" | "heif" | "bmp"
                            )
                        });
                if let Some(ext_static) = passthrough_image_extension(&path_buf) {
                    if let Ok(bytes) = std::fs::read(&path_buf) {
                        if let Some(image) = ClipboardImage::new(bytes, ext_static) {
                            return Some(image);
                        }
                    }
                } else if is_image_file {
                    if let Some(image) = std::fs::read(&path_buf)
                        .ok()
                        .and_then(|bytes| to_png(&bytes))
                    {
                        return Some(image);
                    }
                }
                None
            }
        }
    })
}

#[cfg(target_os = "macos")]
pub fn read_clipboard_image() -> Option<ClipboardImage> {
    read_macos_pasteboard_raw().and_then(decode_macos_raw_pasteboard)
}

#[cfg(target_os = "windows")]
pub fn read_clipboard_image() -> Option<ClipboardImage> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EnumClipboardFormats, GetClipboardData, GetClipboardFormatNameW,
        OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    // Standard Win32 clipboard formats, also needed without the native renderer.
    const CF_DIB_ID: u32 = 8;
    const CF_HDROP_ID: u32 = 15;
    const CF_DIBV5_ID: u32 = 17;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: UB category: FFI boundary UB.
            // Runtime invariant: the guard exists only after a successful OpenClipboard, so this
            // closes the clipboard this thread owns exactly once.
            unsafe { CloseClipboard() };
        }
    }

    // Clipboard managers and the app that just copied hold the clipboard open for a moment, so a
    // single attempt turned a busy clipboard into "no image". Same budget as the type probe.
    let mut opened = false;
    for _ in 0..5 {
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: a null HWND associates the clipboard with the current task, which is
        // the documented way to read it without owning a window.
        if unsafe { OpenClipboard(std::ptr::null_mut::<std::ffi::c_void>() as HWND) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if !opened {
        return None;
    }
    let _guard = ClipboardGuard;

    let read_format = |format: u32| -> Option<Vec<u8>> {
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: called only while this thread holds the clipboard open; the handle
        // stays owned by the clipboard and is only locked for the length GlobalSize reports.
        unsafe {
            let handle = GetClipboardData(format);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            if size == 0 {
                return None;
            }
            let pointer = GlobalLock(handle);
            if pointer.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(pointer as *const u8, size).to_vec();
            GlobalUnlock(handle);
            Some(bytes)
        }
    };

    let mut encoded_formats: Vec<u32> = Vec::new();
    let mut dib_format: Option<u32> = None;
    let mut hdrop_format: Option<u32> = None;
    let mut format = 0u32;
    loop {
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: enumeration runs only while the clipboard is open by this thread.
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            break;
        }
        if format == CF_DIB_ID || format == CF_DIBV5_ID {
            dib_format.get_or_insert(format);
            continue;
        }
        if format == CF_HDROP_ID {
            hdrop_format.get_or_insert(format);
            continue;
        }
        let mut name = [0u16; 64];
        // SAFETY: UB category: FFI boundary UB.
        // Runtime invariant: `name` is a live buffer of the length passed to the call.
        let length =
            unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
        if length > 0 {
            let label = String::from_utf16_lossy(&name[..length as usize]);
            // Browsers register these encoded flavours beside the bitmap; the bytes are sniffed,
            // so the label only has to say "encoded image".
            let label = label.to_ascii_lowercase();
            if matches!(
                label.as_str(),
                "png" | "image/png" | "jfif" | "image/jpeg" | "gif" | "image/gif" | "image/webp"
            ) {
                encoded_formats.push(format);
            }
        }
    }

    for format in encoded_formats {
        if let Some(bytes) = read_format(format) {
            if let Some(extension) = sniff_image_extension(&bytes) {
                if let Some(image) = ClipboardImage::new(bytes, extension) {
                    return Some(image);
                }
            }
        }
    }
    // Paint, Excel and older apps publish only a device-independent bitmap.
    if let Some(image) = dib_format
        .and_then(read_format)
        .and_then(|dib| dib_to_png(&dib))
        .and_then(|bytes| ClipboardImage::new(bytes, "png"))
    {
        return Some(image);
    }
    // An image file copied in Explorer arrives as a file list, which the classifier already
    // calls an image.
    let path = hdrop_format
        .and_then(read_format)
        .and_then(|drop| first_dropped_path(&drop))?;
    let extension = passthrough_image_extension(&path)?;
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| ClipboardImage::new(bytes, extension))
}

/// First path in a packed `DROPFILES` (`CF_HDROP`) payload.
///
/// The header is `pFiles: u32, pt: (i32, i32), fNC: i32, fWide: i32`; the list that follows at
/// `pFiles` is NUL-separated and ends with an empty entry.
pub fn first_dropped_path(drop: &[u8]) -> Option<std::path::PathBuf> {
    let offset = read_u32(drop, 0)? as usize;
    let wide = read_u32(drop, 16)? != 0;
    let list = drop.get(offset..)?;
    let path = if wide {
        let units: Vec<u16> = list
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16(&units).ok()?
    } else {
        let bytes: Vec<u8> = list.iter().copied().take_while(|byte| *byte != 0).collect();
        String::from_utf8(bytes).ok()?
    };
    (!path.is_empty()).then(|| std::path::PathBuf::from(path))
}

/// Longest a clipboard helper may run before it is killed, so a wedged tool cannot hold a paste.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const CLIPBOARD_TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Clipboard helpers to try, in order. Wayland comes first: `wl-paste` reads the compositor's own
/// clipboard, which is the only one that exists under a Wayland session even when XWayland runs.
/// Each format is requested by name because a helper refuses a type the clipboard does not
/// offer; browsers often publish only JPEG or WebP.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const CLIPBOARD_TOOLS: [(&str, &[&str]); 8] = [
    ("wl-paste", &["--type", "image/png"]),
    ("wl-paste", &["--type", "image/jpeg"]),
    ("wl-paste", &["--type", "image/webp"]),
    ("wl-paste", &["--type", "image/gif"]),
    (
        "xclip",
        &["-selection", "clipboard", "-t", "image/png", "-o"],
    ),
    (
        "xclip",
        &["-selection", "clipboard", "-t", "image/jpeg", "-o"],
    ),
    (
        "xclip",
        &["-selection", "clipboard", "-t", "image/webp", "-o"],
    ),
    (
        "xclip",
        &["-selection", "clipboard", "-t", "image/gif", "-o"],
    ),
];

/// Runs one clipboard helper and hands back its stdout bytes.
///
/// A tool that is not installed, exits non-zero, prints nothing, or wedges are all ordinary
/// misses, so the caller moves on to the next helper instead of reporting a clipboard error.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn run_clipboard_tool(program: &str, args: &[&str]) -> Option<Vec<u8>> {
    use std::io::Read;

    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;

    // The payload is drained on its own thread: a helper that writes more than a pipe buffer holds
    // would otherwise block on write until the timeout killed it and the image would be lost.
    let stdout = child.stdout.take()?;
    let drain = std::thread::spawn(move || {
        let mut stdout = stdout;
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });

    let deadline = std::time::Instant::now() + CLIPBOARD_TOOL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = drain.join().unwrap_or_default();
                return status.success().then_some(bytes);
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            // Wedged or unreapable: kill it so the paste fails fast instead of hanging.
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = drain.join();
                return None;
            }
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn read_clipboard_image() -> Option<ClipboardImage> {
    read_clipboard_image_from(&CLIPBOARD_TOOLS)
}

/// Reads the first helper in `tools` that hands back bytes of a format agents accept.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn read_clipboard_image_from(tools: &[(&str, &[&str])]) -> Option<ClipboardImage> {
    for &(program, args) in tools {
        let Some(bytes) = run_clipboard_tool(program, args) else {
            continue;
        };
        // A helper can exit successfully with a payload in a format this build cannot decode;
        // that is a miss, not an image, so only bytes that really are an accepted format travel on.
        if let Some(extension) = sniff_image_extension(&bytes) {
            if let Some(image) = ClipboardImage::new(bytes, extension) {
                return Some(image);
            }
        }
    }

    None
}

#[cfg(target_os = "linux")]
enum GtkClipboardImageRead {
    Image(ClipboardImage),
    NoImage,
    Unavailable,
}

#[cfg(target_os = "linux")]
fn gtk_wayland_lacks_active_window() -> bool {
    use gtk::prelude::*;
    let is_wayland =
        gtk::gdk::Display::default().is_some_and(|display| display.backend().is_wayland());
    if !is_wayland {
        return false;
    }
    !gtk::Window::list_toplevels().into_iter().any(|widget| {
        widget
            .downcast_ref::<gtk::Window>()
            .is_some_and(|win| win.is_active())
    })
}

#[cfg(target_os = "linux")]
fn read_gtk_clipboard_image() -> GtkClipboardImageRead {
    if !gtk::is_initialized_main_thread() {
        return GtkClipboardImageRead::Unavailable;
    }
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    let Some(targets) = clipboard.wait_for_targets() else {
        // On Wayland without focus or an empty/unreachable selection, let CLI fallback try.
        return GtkClipboardImageRead::Unavailable;
    };
    let target_names: Vec<String> = targets.iter().map(|a| a.name().to_string()).collect();
    for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
        if !target_names.iter().any(|t| t == mime) {
            continue;
        }
        let atom = gtk::gdk::Atom::intern(mime);
        if let Some(selection) = clipboard.wait_for_contents(&atom) {
            let bytes = selection.data();
            if let Some(sniffed) = sniff_image_extension(&bytes) {
                if let Some(image) = ClipboardImage::new(bytes, sniffed) {
                    return GtkClipboardImageRead::Image(image);
                }
            }
        }
    }
    GtkClipboardImageRead::NoImage
}

#[cfg(target_os = "linux")]
struct DecodedRgbaImage {
    width: i32,
    height: i32,
    rgba: Vec<u8>,
}

#[cfg(target_os = "linux")]
fn decode_png_rgba_off_thread(png: &[u8]) -> Result<DecodedRgbaImage, String> {
    if sniff_image_extension(png) != Some("png") {
        return Err("clipboard image payload is not a PNG".to_owned());
    }
    let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|err| format!("failed to decode PNG clipboard image: {err}"))?;
    let rgba = decoded.to_rgba8();
    let width = i32::try_from(rgba.width())
        .map_err(|_| "clipboard image width exceeds i32::MAX".to_owned())?;
    let height = i32::try_from(rgba.height())
        .map_err(|_| "clipboard image height exceeds i32::MAX".to_owned())?;
    let byte_len = (rgba.width() as usize)
        .checked_mul(rgba.height() as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "clipboard image dimensions overflow".to_owned())?;
    if width <= 0 || height <= 0 || byte_len > MAX_DECODED_CLIPBOARD_PIXELS_BYTES {
        return Err("clipboard image dimensions exceed limit".to_owned());
    }
    Ok(DecodedRgbaImage {
        width,
        height,
        rgba: rgba.into_raw(),
    })
}

#[cfg(target_os = "linux")]
fn write_gtk_clipboard_rgba(decoded: DecodedRgbaImage) -> Result<(), String> {
    if !gtk::is_initialized_main_thread() {
        return Err("GTK main thread is not initialized".to_owned());
    }
    // On Wayland, GDK silently drops selection writes when no GTK window holds focus; decline so
    // the caller falls back to `wl-copy`.
    if gtk_wayland_lacks_active_window() {
        return Err("Wayland GTK window is not active; fall back to wl-copy".to_owned());
    }
    let rowstride = decoded
        .width
        .checked_mul(4)
        .ok_or_else(|| "clipboard image rowstride overflow".to_owned())?;
    let bytes = gtk::glib::Bytes::from_owned(decoded.rgba);
    let pixbuf = gtk::gdk_pixbuf::Pixbuf::from_bytes(
        &bytes,
        gtk::gdk_pixbuf::Colorspace::Rgb,
        true,
        8,
        decoded.width,
        decoded.height,
        rowstride,
    );
    let clipboard = gtk::Clipboard::get(&gtk::gdk::SELECTION_CLIPBOARD);
    clipboard.set_image(&pixbuf);
    clipboard.store();
    Ok(())
}

/// Reads the clipboard on the thread the platform requires and hands back the bytes.
///
/// macOS pasteboard access follows the same main-thread dispatch the native terminal paste path
/// already uses; Linux tries the native GTK3 clipboard (works on both X11 and Wayland without
/// external CLI tools) before falling back to `wl-paste`/`xclip`; Windows reads on a blocking worker.
pub async fn read_clipboard_image_for_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<Option<ClipboardImage>, IpcError> {
    #[cfg(target_os = "macos")]
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let _ = sender.send(read_macos_pasteboard_raw());
        })
        .map_err(|error| {
            IpcError::internal(format!("Could not dispatch native clipboard read: {error}"))
        })?;
        let raw = receiver.await.map_err(|_| {
            IpcError::internal("Main thread stopped before native clipboard read completed")
        })?;
        match raw {
            None => Ok(None),
            Some(MacosRawPasteboard::Direct(image)) => Ok(Some(image)),
            Some(other) => {
                ferryx_foundation::task::spawn_blocking(move || decode_macos_raw_pasteboard(other))
                    .await
                    .map_err(|error| {
                        IpcError::internal(format!("blocking clipboard decode failed: {error}"))
                    })
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        if app
            .run_on_main_thread(move || {
                let _ = sender.send(read_gtk_clipboard_image());
            })
            .is_ok()
        {
            match receiver.await {
                Ok(GtkClipboardImageRead::Image(image)) => return Ok(Some(image)),
                Ok(GtkClipboardImageRead::NoImage) => return Ok(None),
                Ok(GtkClipboardImageRead::Unavailable) | Err(_) => {}
            }
        }
        ferryx_foundation::task::spawn_blocking(read_clipboard_image)
            .await
            .map_err(|error| IpcError::internal(format!("blocking clipboard read failed: {error}")))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = app;
        ferryx_foundation::task::spawn_blocking(read_clipboard_image)
            .await
            .map_err(|error| IpcError::internal(format!("blocking clipboard read failed: {error}")))
    }
}

/// Ensures an arbitrary supported image payload (PNG/JPEG/WebP/GIF) is encoded as PNG bytes.
pub fn ensure_png_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.is_empty() {
        return Err("Clipboard image is empty".to_owned());
    }
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Ok(bytes.to_vec());
    }
    let decoded = image::load_from_memory(bytes)
        .map_err(|err| format!("Unsupported clipboard image format: {err}"))?;
    let mut out = std::io::Cursor::new(Vec::new());
    decoded
        .write_to(&mut out, image::ImageFormat::Png)
        .map_err(|err| format!("Failed to encode clipboard image as PNG: {err}"))?;
    Ok(out.into_inner())
}

/// Writes PNG bytes to the local OS clipboard.
#[cfg(target_os = "macos")]
pub fn write_clipboard_image_png(png: &[u8]) -> Result<(), String> {
    use objc2_app_kit::{NSPasteboard, NSPasteboardTypePNG};
    use objc2_foundation::NSData;

    if !png.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Err("Invalid PNG image bytes".to_owned());
    }
    objc2::rc::autoreleasepool(|_| {
        let pasteboard = NSPasteboard::generalPasteboard();
        let data = NSData::with_bytes(png);
        pasteboard.clearContents();
        // SAFETY: NSPasteboardTypePNG is an immutable AppKit constant.
        let ok = unsafe { pasteboard.setData_forType(Some(&data), NSPasteboardTypePNG) };
        if ok {
            Ok(())
        } else {
            Err("macOS pasteboard rejected PNG image data".to_owned())
        }
    })
}

/// Writes PNG bytes to the Windows clipboard under both the registered `"PNG"` format and
/// standard `CF_DIB` (32-bit bottom-up BGRA) so Paint, Word, Snipping Tool and browsers all paste.
#[cfg(target_os = "windows")]
pub fn write_clipboard_image_png(png: &[u8]) -> Result<(), String> {
    use windows_sys::Win32::Foundation::{GlobalFree, HWND};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
    };

    const CF_DIB_ID: u32 = 8;

    if !png.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Err("Invalid PNG image bytes".to_owned());
    }
    let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
    // SAFETY: null-terminated UTF-16 string passed to RegisterClipboardFormatW.
    let format = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
    if format == 0 {
        return Err("Failed to register Windows PNG clipboard format".to_owned());
    }
    let dib = png_to_dib(png);
    let mut opened = false;
    for _ in 0..5 {
        // SAFETY: null HWND associates clipboard access with current task.
        if unsafe { OpenClipboard(std::ptr::null_mut::<std::ffi::c_void>() as HWND) } != 0 {
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if !opened {
        return Err("Windows clipboard is currently busy".to_owned());
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }
    let _guard = Guard;
    let put_bytes = |clipboard_format: u32, payload: &[u8]| -> Result<(), String> {
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, payload.len());
            if handle.is_null() {
                return Err("Failed to allocate clipboard memory".to_owned());
            }
            let dst = GlobalLock(handle) as *mut u8;
            if dst.is_null() {
                GlobalFree(handle);
                return Err("Failed to lock clipboard memory".to_owned());
            }
            std::ptr::copy_nonoverlapping(payload.as_ptr(), dst, payload.len());
            GlobalUnlock(handle);
            if SetClipboardData(clipboard_format, handle).is_null() {
                GlobalFree(handle);
                return Err("Failed to write image to Windows clipboard".to_owned());
            }
        }
        Ok(())
    };
    unsafe {
        EmptyClipboard();
    }
    put_bytes(format, png)?;
    if let Some(dib_bytes) = dib {
        let _ = put_bytes(CF_DIB_ID, &dib_bytes);
    }
    Ok(())
}

/// Writes PNG bytes to the Linux clipboard via `wl-copy` (Wayland) or `xclip` (X11).
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn write_clipboard_image_png(png: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::process::{Command, Stdio};

    if !png.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Err("Invalid PNG image bytes".to_owned());
    }
    let helpers: &[(&str, &[&str])] = &[
        ("wl-copy", &["--type", "image/png"]),
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-i"],
        ),
    ];
    for &(program, args) in helpers {
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take() {
            if stdin.write_all(png).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                continue;
            }
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(()),
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
    }
    Err("No Linux clipboard image helper (wl-copy or xclip) succeeded".to_owned())
}

/// Writes PNG bytes to the local OS clipboard on the thread required by the platform.
pub async fn write_clipboard_image_png_for_app<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    png: Vec<u8>,
) -> Result<(), IpcError> {
    #[cfg(target_os = "macos")]
    {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        app.run_on_main_thread(move || {
            let _ = sender.send(write_clipboard_image_png(&png));
        })
        .map_err(|error| {
            IpcError::internal(format!(
                "Could not dispatch native clipboard image write: {error}"
            ))
        })?;
        receiver
            .await
            .map_err(|_| {
                IpcError::internal(
                    "Main thread stopped before native clipboard image write completed",
                )
            })?
            .map_err(IpcError::internal)
    }
    #[cfg(target_os = "linux")]
    {
        let (decoded, png) = ferryx_foundation::task::spawn_blocking(move || {
            let decoded = decode_png_rgba_off_thread(&png);
            (decoded, png)
        })
        .await
        .map_err(|error| {
            IpcError::internal(format!("blocking clipboard image decode failed: {error}"))
        })?;
        if let Ok(decoded) = decoded {
            let (sender, receiver) = tokio::sync::oneshot::channel();
            if app
                .run_on_main_thread(move || {
                    let _ = sender.send(write_gtk_clipboard_rgba(decoded));
                })
                .is_ok()
            {
                if let Ok(Ok(())) = receiver.await {
                    return Ok(());
                }
            }
        }
        ferryx_foundation::task::spawn_blocking(move || write_clipboard_image_png(&png))
            .await
            .map_err(|error| {
                IpcError::internal(format!("blocking clipboard image write failed: {error}"))
            })?
            .map_err(IpcError::internal)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = app;
        ferryx_foundation::task::spawn_blocking(move || write_clipboard_image_png(&png))
            .await
            .map_err(|error| {
                IpcError::internal(format!("blocking clipboard image write failed: {error}"))
            })?
            .map_err(IpcError::internal)
    }
}

/// Maximum decoded RGBA/DIB pixel buffer size (64 MiB) so malformed PNG headers with huge
/// dimensions cannot trigger OOM or truncate `biSizeImage`.
const MAX_DECODED_CLIPBOARD_PIXELS_BYTES: usize = 64 * 1024 * 1024;

/// Encodes a PNG image as a packed 32-bit bottom-up `BI_RGB` Windows `CF_DIB` payload.
pub fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png).ok()?;
    let rgba = decoded.to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    if width == 0 || height == 0 || width > i32::MAX as u32 || height > i32::MAX as u32 {
        return None;
    }
    let image_size = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if image_size > MAX_DECODED_CLIPBOARD_PIXELS_BYTES {
        return None;
    }
    let image_size_u32 = u32::try_from(image_size).ok()?;
    let total_size = BITMAP_INFO_HEADER_BYTES.checked_add(image_size)?;
    let mut dib = Vec::with_capacity(total_size);
    dib.extend_from_slice(&(BITMAP_INFO_HEADER_BYTES as u32).to_le_bytes()); // biSize
    dib.extend_from_slice(&(width as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&(height as i32).to_le_bytes()); // biHeight (positive = bottom-up)
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&BI_RGB.to_le_bytes()); // biCompression
    dib.extend_from_slice(&image_size_u32.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    dib.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    dib.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant
    for y in (0..height).rev() {
        for x in 0..width {
            let px = rgba.get_pixel(x, y).0;
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    Some(dib)
}

const BITMAP_INFO_HEADER_BYTES: usize = 40;
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    read_u32(bytes, offset).map(|value| value as i32)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

/// Encodes a packed Windows DIB (`CF_DIB`/`CF_DIBV5` payload) as PNG.
///
/// Only the uncompressed 24/32-bit forms the clipboard actually carries are supported; anything
/// else returns `None` so the caller can fall back instead of shipping a corrupt file.
pub fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
    let header_bytes = read_u32(dib, 0)? as usize;
    if header_bytes < BITMAP_INFO_HEADER_BYTES || header_bytes > dib.len() {
        return None;
    }
    let width = read_i32(dib, 4)?;
    let raw_height = read_i32(dib, 8)?;
    let bit_count = read_u16(dib, 14)?;
    let compression = read_u32(dib, 16)?;
    let colors_used = read_u32(dib, 32)? as usize;

    if width <= 0 || raw_height == 0 || !matches!(bit_count, 24 | 32) {
        return None;
    }
    // BI_BITFIELDS is accepted only in its default channel order, which is the only layout the
    // clipboard produces for 32-bit bitmaps.
    if compression != BI_RGB && !(compression == BI_BITFIELDS && bit_count == 32) {
        return None;
    }
    // A bottom-up bitmap stores its first row last; a negative height means top-down.
    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs() as usize;
    let width = width as usize;

    let mut pixel_offset = header_bytes;
    if compression == BI_BITFIELDS && header_bytes == BITMAP_INFO_HEADER_BYTES {
        // A v3 header keeps its channel masks between the header and the pixels.
        pixel_offset += 12;
    }
    pixel_offset += colors_used * 4;

    let channels = bit_count as usize / 8;
    let stride = width
        .checked_mul(channels)?
        .checked_add(3)?
        .checked_div(4)?
        .checked_mul(4)?;
    let pixels = dib.get(pixel_offset..)?;
    if pixels.len() < stride.checked_mul(height)? {
        return None;
    }

    let mut rgba = Vec::with_capacity(width.checked_mul(height)?.checked_mul(4)?);
    let mut any_alpha = false;
    for row in 0..height {
        let source_row = if top_down { row } else { height - 1 - row };
        let start = source_row * stride;
        for column in 0..width {
            let pixel = &pixels[start + column * channels..start + (column + 1) * channels];
            let alpha = if channels == 4 { pixel[3] } else { 255 };
            any_alpha |= alpha != 0;
            rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], alpha]);
        }
    }
    // 32-bit BI_RGB carries an undefined fourth byte that older producers leave zeroed; treating
    // it as alpha would encode a fully transparent image.
    if channels == 4 && !any_alpha {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }

    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgba).ok()?;
    writer.finish().ok()?;
    Some(png)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalClipboardImagePaste {
    pub local_path: String,
    pub byte_length: usize,
}

/// An agent running in a local terminal reads this machine's clipboard itself when it gets its
/// paste chord, and only then turns the image into an attachment; a pasted file path stays plain
/// text to it. A manually typed SSH session still needs the upload, because the agent behind it
/// can only read the remote host's clipboard.
pub async fn agent_reads_clipboard_itself<D, DF>(
    session_id: Option<String>,
    detect: &D,
) -> Result<bool, IpcError>
where
    D: Fn(String) -> DF,
    DF: std::future::Future<Output = Result<Option<ManualSshProcess>, IpcError>>,
{
    match session_id {
        Some(id) => Ok(detect(id).await?.is_none()),
        None => Ok(true),
    }
}

/// Routes a paste to the destination that can read it. A detected manual SSH must be the same
/// process before and after the transfer, so an ssh that exits or is replaced mid-upload never
/// inserts a path from the wrong host. Detection failures never degrade to a local save.
pub async fn paste_image_for_session<D, DF, U, UF>(
    image: ClipboardImage,
    session_id: Option<String>,
    detect: D,
    upload: U,
) -> Result<LocalClipboardImagePaste, IpcError>
where
    D: Fn(String) -> DF,
    DF: std::future::Future<Output = Result<Option<ManualSshProcess>, IpcError>>,
    U: FnOnce(ManualSshProcess, String, Vec<u8>) -> UF,
    UF: std::future::Future<Output = Result<String, IpcError>>,
{
    let byte_length = image.bytes.len();
    if byte_length > MAX_CLIPBOARD_IMAGE_BYTES {
        return Err(IpcError::new(
            IpcErrorCode::PayloadTooLarge,
            format!(
                "Clipboard image exceeds maximum size of {} bytes",
                MAX_CLIPBOARD_IMAGE_BYTES
            ),
        ));
    }

    let file_name = format!("{}.{}", uuid::Uuid::new_v4(), image.extension);
    let before = match session_id.clone() {
        Some(id) => detect(id).await?,
        None => None,
    };
    let Some(before) = before else {
        let path = ferryx_foundation::blocking::run_blocking(move || {
            save_paste_file(&file_name, &image.bytes)
        })
        .await?;
        // An ssh started while the file was written would receive a path its host cannot read.
        if let Some(id) = session_id {
            if detect(id).await?.is_some() {
                return Err(changed_during_paste());
            }
        }
        return Ok(LocalClipboardImagePaste {
            local_path: path.to_string_lossy().to_string(),
            byte_length,
        });
    };
    let remote_path = upload(before.clone(), file_name, image.bytes).await?;
    let after = detect(session_id.unwrap_or_default()).await?;
    if after.as_ref() != Some(&before) {
        return Err(changed_during_paste());
    }
    Ok(LocalClipboardImagePaste {
        local_path: remote_path,
        byte_length,
    })
}

fn changed_during_paste() -> IpcError {
    IpcError::new(
        IpcErrorCode::Unsupported,
        "The SSH session changed during the image paste",
    )
    .with_details(serde_json::json!({ "code": CODE_CHANGED }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_terminal_runtime::manual_ssh::{CODE_AMBIGUOUS, CODE_IO};
    use std::sync::Mutex as StdMutex;

    fn ssh(pid: u32) -> ManualSshProcess {
        ManualSshProcess {
            pid,
            foreground_group: pid,
            argv: vec!["ssh".into(), "box".into()],
            executable: None,
            cwd: None,
        }
    }

    fn png() -> ClipboardImage {
        ClipboardImage {
            bytes: vec![1, 2, 3],
            extension: "png",
        }
    }

    async fn route(
        answers: Vec<Result<Option<ManualSshProcess>, IpcError>>,
    ) -> Result<LocalClipboardImagePaste, IpcError> {
        let answers = StdMutex::new(answers.into_iter());
        paste_image_for_session(
            png(),
            Some("s1".into()),
            |_| {
                let next = answers
                    .lock()
                    .unwrap()
                    .next()
                    .expect("unexpected detect call");
                async move { next }
            },
            |_, name, _| async move { Ok(format!("/tmp/ferryx-paste/{name}")) },
        )
        .await
    }

    #[tokio::test]
    async fn manual_ssh_returns_remote_path_when_owner_is_unchanged() {
        let paste = route(vec![Ok(Some(ssh(7))), Ok(Some(ssh(7)))])
            .await
            .unwrap();
        assert!(paste.local_path.starts_with("/tmp/ferryx-paste/"));
        assert_eq!(paste.byte_length, 3);
    }

    #[tokio::test]
    async fn local_agent_reads_clipboard_unless_a_manual_ssh_owns_the_terminal() {
        let local = |_: String| async { Ok(None) };
        let remote = |_: String| async { Ok(Some(ssh(7))) };
        assert!(agent_reads_clipboard_itself(Some("s1".into()), &local)
            .await
            .unwrap());
        assert!(agent_reads_clipboard_itself(None, &remote).await.unwrap());
        assert!(!agent_reads_clipboard_itself(Some("s1".into()), &remote)
            .await
            .unwrap());
        let failing = |_: String| async { Err(changed_during_paste()) };
        assert!(agent_reads_clipboard_itself(Some("s1".into()), &failing)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn manual_ssh_replaced_during_upload_fails() {
        for after in [None, Some(ssh(8))] {
            let err = route(vec![Ok(Some(ssh(7))), Ok(after)]).await.unwrap_err();
            assert_eq!(err.details.unwrap()["code"], CODE_CHANGED);
        }
    }

    #[tokio::test]
    async fn ssh_started_during_local_save_fails() {
        let err = route(vec![Ok(None), Ok(Some(ssh(9)))]).await.unwrap_err();
        assert_eq!(err.details.unwrap()["code"], CODE_CHANGED);
    }

    #[tokio::test]
    async fn detection_errors_never_fall_back_to_local_save() {
        let old_daemon = ferryx_daemon_client::daemon::client::manual_ssh_response(
            ferryx_daemon_client::daemon::protocol::DaemonResponse::Error {
                message: "Malformed request: unknown variant".into(),
                code: None,
                details: None,
            },
        )
        .unwrap_err();
        assert!(matches!(
            old_daemon.code,
            IpcErrorCode::DaemonProtocolMismatch
        ));
        let err = route(vec![Err(old_daemon)]).await.unwrap_err();
        assert!(matches!(err.code, IpcErrorCode::DaemonProtocolMismatch));
    }

    #[test]
    fn structured_detection_codes_map_to_unsupported() {
        let err = ferryx_daemon_client::daemon::client::manual_ssh_response(
            ferryx_daemon_client::daemon::protocol::DaemonResponse::Error {
                message: "Multiple SSH clients own this terminal".into(),
                code: Some(CODE_AMBIGUOUS.into()),
                details: None,
            },
        )
        .unwrap_err();
        assert!(matches!(err.code, IpcErrorCode::Unsupported));
        let io = ferryx_daemon_client::daemon::client::manual_ssh_response(
            ferryx_daemon_client::daemon::protocol::DaemonResponse::Error {
                message: "proc_listpgrppids failed".into(),
                code: Some(CODE_IO.into()),
                details: None,
            },
        )
        .unwrap_err();
        assert!(matches!(io.code, IpcErrorCode::IoError));
    }

    fn bitmap_info_header(width: i32, height: i32, bit_count: u16, compression: u32) -> Vec<u8> {
        let mut header = Vec::new();
        header.extend_from_slice(&(BITMAP_INFO_HEADER_BYTES as u32).to_le_bytes());
        header.extend_from_slice(&width.to_le_bytes());
        header.extend_from_slice(&height.to_le_bytes());
        header.extend_from_slice(&1u16.to_le_bytes());
        header.extend_from_slice(&bit_count.to_le_bytes());
        header.extend_from_slice(&compression.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&0i32.to_le_bytes());
        header.extend_from_slice(&0i32.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header.extend_from_slice(&0u32.to_le_bytes());
        header
    }

    fn decode(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().expect("read png info");
        let mut buffer = vec![0; reader.output_buffer_size().expect("output size")];
        let info = reader.next_frame(&mut buffer).expect("decode frame");
        buffer.truncate(info.buffer_size());
        (info.width, info.height, buffer)
    }

    #[test]
    fn bottom_up_24bpp_dib_is_flipped_and_converted_to_rgba() {
        // One pixel per row, BGR plus one padding byte, bottom row stored first.
        let mut dib = bitmap_info_header(1, 2, 24, BI_RGB);
        dib.extend_from_slice(&[255, 0, 0, 0]);
        dib.extend_from_slice(&[0, 0, 255, 0]);

        let (width, height, pixels) = decode(&dib_to_png(&dib).expect("convert"));
        assert_eq!((width, height), (1, 2));
        assert_eq!(pixels, vec![255, 0, 0, 255, 0, 0, 255, 255]);
    }

    #[test]
    fn top_down_dib_keeps_row_order() {
        let mut dib = bitmap_info_header(1, -2, 24, BI_RGB);
        dib.extend_from_slice(&[255, 0, 0, 0]);
        dib.extend_from_slice(&[0, 0, 255, 0]);

        let (_, _, pixels) = decode(&dib_to_png(&dib).expect("convert"));
        assert_eq!(pixels, vec![0, 0, 255, 255, 255, 0, 0, 255]);
    }

    #[test]
    fn zeroed_alpha_channel_is_treated_as_opaque() {
        let mut dib = bitmap_info_header(2, 1, 32, BI_RGB);
        dib.extend_from_slice(&[10, 20, 30, 0, 40, 50, 60, 0]);

        let (_, _, pixels) = decode(&dib_to_png(&dib).expect("convert"));
        assert_eq!(pixels, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }

    #[test]
    fn real_alpha_channel_survives() {
        let mut dib = bitmap_info_header(2, 1, 32, BI_BITFIELDS);
        dib.extend_from_slice(&[0u8; 12]);
        dib.extend_from_slice(&[10, 20, 30, 128, 40, 50, 60, 0]);

        let (_, _, pixels) = decode(&dib_to_png(&dib).expect("convert"));
        assert_eq!(pixels, vec![30, 20, 10, 128, 60, 50, 40, 0]);
    }

    #[test]
    fn unsupported_and_truncated_bitmaps_are_rejected() {
        assert_eq!(dib_to_png(&[]), None);
        assert_eq!(dib_to_png(&bitmap_info_header(1, 1, 24, BI_RGB)), None);
        let mut palette_indexed = bitmap_info_header(1, 1, 8, BI_RGB);
        palette_indexed.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(dib_to_png(&palette_indexed), None);
        let mut compressed = bitmap_info_header(1, 1, 24, 1);
        compressed.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(dib_to_png(&compressed), None);
    }

    #[test]
    fn png_to_dib_round_trips_through_dib_to_png() {
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("header");
            writer
                .write_image_data(&[
                    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 12, 34, 56, 200,
                ])
                .expect("write");
        }
        let dib = png_to_dib(&png).expect("png_to_dib must encode 32-bit DIB");
        let roundtripped = dib_to_png(&dib).expect("dib_to_png must decode generated DIB");
        let decoded = image::load_from_memory(&roundtripped)
            .expect("round-tripped PNG must decode")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(decoded.get_pixel(0, 1).0, [0, 0, 255, 255]);
        assert_eq!(decoded.get_pixel(1, 1).0, [12, 34, 56, 200]);
    }

    #[test]
    fn an_empty_pasteboard_payload_never_becomes_a_clipboard_image() {
        assert_eq!(ClipboardImage::new(Vec::new(), "png"), None);
        assert!(ClipboardImage::new(vec![1, 2, 3], "png").is_some());
    }

    #[test]
    fn image_bytes_are_labelled_by_their_own_format() {
        assert_eq!(
            sniff_image_extension(&[0x89, 0x50, 0x4E, 0x47, 0x0D]),
            Some("png")
        );
        assert_eq!(
            sniff_image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("jpg")
        );
        assert_eq!(sniff_image_extension(b"GIF89a"), Some("gif"));
        assert_eq!(sniff_image_extension(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(sniff_image_extension(b"RIFF\0\0\0\0WAVEfmt "), None);
        assert_eq!(sniff_image_extension(b"II*\0"), None);
        assert_eq!(sniff_image_extension(&[]), None);
    }

    #[test]
    fn first_dropped_path_reads_wide_and_ansi_file_lists() {
        let header = |wide: u32| {
            let mut h = Vec::new();
            h.extend_from_slice(&20u32.to_le_bytes());
            h.extend_from_slice(&[0u8; 8]);
            h.extend_from_slice(&0u32.to_le_bytes());
            h.extend_from_slice(&wide.to_le_bytes());
            h
        };
        let mut wide = header(1);
        for unit in "C:\\shots\\a.png".encode_utf16().chain([0, 0]) {
            wide.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(
            first_dropped_path(&wide),
            Some(std::path::PathBuf::from("C:\\shots\\a.png"))
        );

        let mut ansi = header(0);
        ansi.extend_from_slice(b"C:\\b.jpg\0\0");
        assert_eq!(
            first_dropped_path(&ansi),
            Some(std::path::PathBuf::from("C:\\b.jpg"))
        );

        assert_eq!(first_dropped_path(&header(1)), None);
        assert_eq!(first_dropped_path(&[1, 2]), None);
        assert_eq!(
            passthrough_image_extension(std::path::Path::new("x.JPEG")),
            Some("jpg")
        );
        assert_eq!(
            passthrough_image_extension(std::path::Path::new("x.tiff")),
            None
        );
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn a_missing_clipboard_tool_is_a_miss_rather_than_a_panic() {
        // No helper is installed under this name, which is what a host with neither `wl-paste`
        // nor `xclip` looks like: the read comes back empty instead of failing the paste.
        let absent: [(&str, &[&str]); 1] = [("ferryx-no-such-clipboard-tool", &["--type"])];

        assert_eq!(read_clipboard_image_from(&absent), None);
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    #[test]
    fn a_wedged_clipboard_tool_is_killed_instead_of_holding_the_paste() {
        let wedged: [(&str, &[&str]); 1] = [("sleep", &["30"])];

        let started = std::time::Instant::now();
        assert_eq!(read_clipboard_image_from(&wedged), None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "a wedged helper must be killed at the timeout, not waited out"
        );
    }
}
