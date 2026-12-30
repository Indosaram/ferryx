//! macOS text and PNG clipboard synchronization over `NSPasteboard`.
//!
//! `NSPasteboard.changeCount` is the analogue of Win32's
//! `GetClipboardSequenceNumber`, so this backend reuses the host's
//! sequence-based [`ClipboardEchoSuppressor`]: a remote write records the
//! resulting change count and text hash so the next poll does not bounce the
//! client's own text back to it.
//!
//! The general pasteboard belongs to the logged-in Aqua session. The shipped
//! host runs as a per-user LaunchAgent (`/Applications/MahoRDHost.app`), so it
//! sees the user's pasteboard. A LaunchDaemon or pre-login context has no
//! pasteboard server; AppKit then reports writes as rejected and reads as
//! empty, which this backend surfaces as [`ClipboardError::Unavailable`] or
//! `Ok(None)` instead of failing the session.
//!
//! Selections marked `org.nspasteboard.ConcealedType` / `TransientType`
//! (password managers) or `com.apple.is-remote-clipboard` (macOS Universal
//! Clipboard promises) are never materialized or sent to the client.
//! Remote writes use `NSPasteboardContentsOptions::CurrentHostOnly` so macOS
//! Universal Clipboard does not re-broadcast them back to the peer.

use ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES;
use std::time::Duration;
use thiserror::Error;

use crate::windows_logic::ClipboardEchoSuppressor;

pub const POLL_INTERVAL: Duration = Duration::from_millis(500);
const MAX_CLIPBOARD_TEXT_LIMIT: usize = MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize;
const MAX_TIFF_INPUT_BYTES: usize = 64 * 1024 * 1024;

const CONCEALED_TYPES: [&str; 3] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
    "com.apple.is-remote-clipboard",
];

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("macOS pasteboard unavailable in this session")]
    Unavailable,
    #[error("clipboard text exceeds the 2 MiB protocol limit")]
    TooLarge,
    #[error("invalid clipboard image: {0}")]
    Image(#[from] std::io::Error),
}

/// Minimal pasteboard surface the synchronizer needs; faked in tests.
pub trait Pasteboard {
    /// Whether the session currently exposes a pasteboard server.
    fn available(&self) -> bool {
        true
    }
    fn change_count(&self) -> i64;
    fn types(&self) -> Vec<String>;
    fn text(&self) -> Option<String>;
    fn png(&self) -> Option<Vec<u8>>;
    fn tiff(&self) -> Option<Vec<u8>> {
        None
    }
    /// Replaces the pasteboard contents; returns false when AppKit rejects it.
    fn set_text(&self, text: &str) -> bool;
    fn set_png(&self, bytes: &[u8]) -> bool;
}

/// Queries `+[NSPasteboard generalPasteboard]` without assuming non-null.
///
/// AppKit returns `nil` when the process is outside a live Aqua session
/// (LaunchDaemon, pre-login, or after a WindowServer restart). Calling
/// `objc2_app_kit::NSPasteboard::generalPasteboard()` directly panics in that
/// case instead of letting the backend degrade to [`ClipboardError::Unavailable`].
fn general_pasteboard() -> Option<objc2::rc::Retained<objc2_app_kit::NSPasteboard>> {
    use objc2::{class, msg_send};
    // SAFETY: `+[NSPasteboard generalPasteboard]` takes no arguments and
    // returns an autoreleased `NSPasteboard *` or `nil`. Every caller runs
    // inside `objc2::rc::autoreleasepool`.
    unsafe { msg_send![class!(NSPasteboard), generalPasteboard] }
}

fn set_pasteboard_text_local_only(pasteboard: &objc2_app_kit::NSPasteboard, text: &str) -> bool {
    let text = objc2_foundation::NSString::from_str(text);
    pasteboard.prepareForNewContentsWithOptions(
        objc2_app_kit::NSPasteboardContentsOptions::CurrentHostOnly,
    );
    // SAFETY: NSPasteboardTypeString is an immutable AppKit constant.
    unsafe { pasteboard.setString_forType(&text, objc2_app_kit::NSPasteboardTypeString) }
}

fn set_pasteboard_png_local_only(pasteboard: &objc2_app_kit::NSPasteboard, bytes: &[u8]) -> bool {
    let data = objc2_foundation::NSData::with_bytes(bytes);
    pasteboard.prepareForNewContentsWithOptions(
        objc2_app_kit::NSPasteboardContentsOptions::CurrentHostOnly,
    );
    // SAFETY: NSPasteboardTypePNG is an immutable AppKit constant.
    unsafe { pasteboard.setData_forType(Some(&data), objc2_app_kit::NSPasteboardTypePNG) }
}

/// `NSPasteboard.generalPasteboard`. Each call runs inside an autorelease pool
/// because the session loop is a plain Rust thread without one.
#[derive(Debug, Default, Clone, Copy)]
pub struct GeneralPasteboard;

impl Pasteboard for GeneralPasteboard {
    fn available(&self) -> bool {
        objc2::rc::autoreleasepool(|_| general_pasteboard().is_some())
    }

    fn change_count(&self) -> i64 {
        objc2::rc::autoreleasepool(|_| {
            general_pasteboard().map_or(0, |pasteboard| pasteboard.changeCount() as i64)
        })
    }

    fn types(&self) -> Vec<String> {
        objc2::rc::autoreleasepool(|_| {
            general_pasteboard()
                .and_then(|pasteboard| pasteboard.types())
                .map(|types| types.iter().map(|ty| ty.to_string()).collect())
                .unwrap_or_default()
        })
    }

    fn text(&self) -> Option<String> {
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = general_pasteboard()?;
            // SAFETY: NSPasteboardTypeString is an immutable AppKit constant.
            unsafe { pasteboard.stringForType(objc2_app_kit::NSPasteboardTypeString) }
                .map(|text| text.to_string())
        })
    }

    fn png(&self) -> Option<Vec<u8>> {
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = general_pasteboard()?;
            // SAFETY: NSPasteboardTypePNG is an immutable AppKit constant.
            let data = unsafe { pasteboard.dataForType(objc2_app_kit::NSPasteboardTypePNG) }?;
            (data.len() <= crate::clipboard_image::LIMIT).then(|| data.to_vec())
        })
    }

    fn tiff(&self) -> Option<Vec<u8>> {
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = general_pasteboard()?;
            // SAFETY: NSPasteboardTypeTIFF is an immutable AppKit constant.
            let data = unsafe { pasteboard.dataForType(objc2_app_kit::NSPasteboardTypeTIFF) }?;
            (data.len() <= MAX_TIFF_INPUT_BYTES).then(|| data.to_vec())
        })
    }

    fn set_text(&self, text: &str) -> bool {
        objc2::rc::autoreleasepool(|_| {
            let Some(pasteboard) = general_pasteboard() else {
                return false;
            };
            set_pasteboard_text_local_only(&pasteboard, text)
        })
    }

    fn set_png(&self, bytes: &[u8]) -> bool {
        objc2::rc::autoreleasepool(|_| {
            let Some(pasteboard) = general_pasteboard() else {
                return false;
            };
            set_pasteboard_png_local_only(&pasteboard, bytes)
        })
    }
}

/// Converts `public.tiff` bytes to PNG using AppKit's `NSBitmapImageRep`
/// inside an autorelease pool (zero extra crate dependencies).
fn tiff_to_png(tiff: &[u8]) -> Option<Vec<u8>> {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSData;

    if tiff.is_empty() || tiff.len() > MAX_TIFF_INPUT_BYTES {
        return None;
    }
    objc2::rc::autoreleasepool(|_| {
        let data = NSData::with_bytes(tiff);
        // SAFETY: `NSBitmapImageRep` + `imageRepWithData:` takes an `NSData *`
        // and returns an autoreleased `NSBitmapImageRep *` or nil.
        let rep: Option<Retained<AnyObject>> =
            unsafe { msg_send![class!(NSBitmapImageRep), imageRepWithData: &*data] };
        let rep = rep?;
        // SAFETY: `+[NSDictionary dictionary]` returns an empty autoreleased dictionary.
        let empty_props: Retained<AnyObject> =
            unsafe { msg_send![class!(NSDictionary), dictionary] };
        // `NSBitmapImageFileTypePNG` == 4 (`NSUInteger`).
        const NS_BITMAP_IMAGE_FILE_TYPE_PNG: usize = 4;
        // SAFETY: `representationUsingType:properties:` returns an autoreleased `NSData *` or nil.
        let png_data: Option<Retained<NSData>> = unsafe {
            msg_send![
                &*rep,
                representationUsingType: NS_BITMAP_IMAGE_FILE_TYPE_PNG,
                properties: &*empty_props
            ]
        };
        let png_data = png_data?;
        (png_data.len() <= crate::clipboard_image::LIMIT).then(|| png_data.to_vec())
    })
}

/// `changeCount` is an NSInteger; the shared suppressor compares u32
/// sequences, and only equality matters, so truncation is harmless.
fn sequence(change_count: i64) -> u32 {
    change_count as u32
}

pub struct MacClipboard<P: Pasteboard = GeneralPasteboard> {
    pasteboard: P,
    suppressor: ClipboardEchoSuppressor,
    initialized: bool,
    image: Option<Vec<u8>>,
    image_change_count: Option<i64>,
}

impl MacClipboard<GeneralPasteboard> {
    pub fn new() -> Self {
        Self::with_pasteboard(GeneralPasteboard)
    }
}

impl Default for MacClipboard<GeneralPasteboard> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Pasteboard> MacClipboard<P> {
    /// Starts from the current change count so whatever the user already had
    /// copied is not pushed to a freshly connected client.
    pub fn with_pasteboard(pasteboard: P) -> Self {
        let mut suppressor = ClipboardEchoSuppressor::default();
        let (initialized, image_change_count) = if pasteboard.available() {
            let current = pasteboard.change_count();
            suppressor.start(sequence(current));
            (true, Some(current))
        } else {
            (false, None)
        };
        Self {
            pasteboard,
            suppressor,
            initialized,
            image: None,
            image_change_count,
        }
    }

    /// Seeds the baseline change count once the pasteboard becomes available
    /// so a delayed Aqua session never pushes stale pre-existing clipboard contents.
    fn ready_for_poll(&mut self) -> bool {
        if !self.pasteboard.available() {
            return false;
        }
        if !self.initialized {
            let current = self.pasteboard.change_count();
            self.suppressor.start(sequence(current));
            self.image_change_count = Some(current);
            self.initialized = true;
            return false;
        }
        true
    }

    fn concealed(&self) -> bool {
        self.pasteboard
            .types()
            .iter()
            .any(|ty| CONCEALED_TYPES.contains(&ty.as_str()))
    }

    /// Poll once. `Ok(None)` means unchanged, echo-suppressed, concealed,
    /// empty, non-text, unavailable, or over the protocol's 2 MiB UTF-8 cap.
    pub fn poll(&mut self) -> Result<Option<String>, ClipboardError> {
        if !self.ready_for_poll() {
            return Ok(None);
        }
        if !self
            .suppressor
            .observe_sequence(sequence(self.pasteboard.change_count()))
        {
            return Ok(None);
        }
        if self.concealed() {
            return Ok(None);
        }
        let Some(text) = self.pasteboard.text() else {
            return Ok(None);
        };
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_LIMIT {
            return Ok(None);
        }
        Ok(self.suppressor.observe_text(&text).then_some(text))
    }

    /// Reads the current non-concealed clipboard text on demand (e.g. for `ClipboardSyncRequest`),
    /// ignoring change-count diffing while still honoring concealed-type and size limits.
    pub fn read_snapshot(&self) -> Result<Option<String>, ClipboardError> {
        if !self.pasteboard.available() || self.concealed() {
            return Ok(None);
        }
        let Some(text) = self.pasteboard.text() else {
            return Ok(None);
        };
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_LIMIT {
            return Ok(None);
        }
        Ok(Some(text))
    }

    pub fn apply_remote_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        if text.len() > MAX_CLIPBOARD_TEXT_LIMIT {
            return Err(ClipboardError::TooLarge);
        }
        if !self.pasteboard.available() || !self.pasteboard.set_text(text) {
            return Err(ClipboardError::Unavailable);
        }
        let change_count = self.pasteboard.change_count();
        self.initialized = true;
        self.suppressor
            .record_remote_write(sequence(change_count), text);
        self.image = None;
        self.image_change_count = Some(change_count);
        Ok(())
    }

    pub fn apply_remote_image(&mut self, bytes: &[u8]) -> Result<(), ClipboardError> {
        crate::clipboard_image::validate_png(bytes)?;
        if !self.pasteboard.available() || !self.pasteboard.set_png(bytes) {
            return Err(ClipboardError::Unavailable);
        }
        let change_count = self.pasteboard.change_count();
        self.initialized = true;
        // Mark the text side as seen too, so the image write does not look
        // like a fresh local change to the text poll.
        self.suppressor
            .record_remote_write(sequence(change_count), "");
        self.image = Some(bytes.to_vec());
        self.image_change_count = Some(change_count);
        Ok(())
    }

    /// Reads `public.png` (or converts `public.tiff` to PNG) only when the
    /// change count moved, so a large image is not copied out every 500 ms.
    pub fn poll_image(&mut self) -> Result<Option<Vec<u8>>, ClipboardError> {
        if !self.ready_for_poll() {
            return Ok(None);
        }
        let change_count = self.pasteboard.change_count();
        if self.image_change_count == Some(change_count) {
            return Ok(None);
        }
        self.image_change_count = Some(change_count);
        if self.concealed() {
            return Ok(None);
        }
        let bytes = match self.pasteboard.png() {
            Some(png) => png,
            None => match self.pasteboard.tiff().and_then(|tiff| tiff_to_png(&tiff)) {
                Some(png) => png,
                None => {
                    self.image = None;
                    return Ok(None);
                }
            },
        };
        crate::clipboard_image::validate_png(&bytes)?;
        if self.image.as_ref() == Some(&bytes) {
            return Ok(None);
        }
        self.image = Some(bytes.clone());
        Ok(Some(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        available: RefCell<bool>,
        count: RefCell<i64>,
        types: RefCell<Vec<String>>,
        text: RefCell<Option<String>>,
        png: RefCell<Option<Vec<u8>>>,
        tiff: RefCell<Option<Vec<u8>>>,
        payload_reads: RefCell<usize>,
        reject_writes: bool,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                available: RefCell::new(true),
                count: RefCell::new(0),
                types: RefCell::new(Vec::new()),
                text: RefCell::new(None),
                png: RefCell::new(None),
                tiff: RefCell::new(None),
                payload_reads: RefCell::new(0),
                reject_writes: false,
            }
        }
    }

    impl Fake {
        fn local_copy(&self, text: &str) {
            *self.count.borrow_mut() += 1;
            *self.text.borrow_mut() = Some(text.to_owned());
            *self.png.borrow_mut() = None;
            *self.tiff.borrow_mut() = None;
            *self.types.borrow_mut() = vec!["public.utf8-plain-text".to_owned()];
        }
    }

    impl Pasteboard for &Fake {
        fn available(&self) -> bool {
            *self.available.borrow()
        }
        fn change_count(&self) -> i64 {
            *self.count.borrow()
        }
        fn types(&self) -> Vec<String> {
            self.types.borrow().clone()
        }
        fn text(&self) -> Option<String> {
            *self.payload_reads.borrow_mut() += 1;
            self.text.borrow().clone()
        }
        fn png(&self) -> Option<Vec<u8>> {
            *self.payload_reads.borrow_mut() += 1;
            self.png.borrow().clone()
        }
        fn tiff(&self) -> Option<Vec<u8>> {
            *self.payload_reads.borrow_mut() += 1;
            self.tiff.borrow().clone()
        }
        fn set_text(&self, text: &str) -> bool {
            if self.reject_writes {
                return false;
            }
            self.local_copy(text);
            true
        }
        fn set_png(&self, bytes: &[u8]) -> bool {
            if self.reject_writes {
                return false;
            }
            *self.count.borrow_mut() += 1;
            *self.text.borrow_mut() = None;
            *self.png.borrow_mut() = Some(bytes.to_vec());
            *self.types.borrow_mut() = vec!["public.png".to_owned()];
            true
        }
    }

    fn png() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgb);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[1, 2, 3]).unwrap();
        }
        bytes
    }

    #[test]
    fn existing_selection_is_not_sent_on_connect() {
        let fake = Fake::default();
        fake.local_copy("before session");
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        assert_eq!(clipboard.poll().unwrap(), None);
    }

    #[test]
    fn change_count_poll_sends_each_local_change_once() {
        let fake = Fake::default();
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        fake.local_copy("hello");
        assert_eq!(clipboard.poll().unwrap().as_deref(), Some("hello"));
        assert_eq!(clipboard.poll().unwrap(), None, "unchanged count");
        fake.local_copy("hello");
        assert_eq!(clipboard.poll().unwrap(), None, "same text recopied");
        fake.local_copy("world");
        assert_eq!(clipboard.poll().unwrap().as_deref(), Some("world"));
    }

    #[test]
    fn remote_text_is_not_echoed_back() {
        let fake = Fake::default();
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        clipboard.apply_remote_text("from client").unwrap();
        assert_eq!(fake.text.borrow().as_deref(), Some("from client"));
        assert_eq!(clipboard.poll().unwrap(), None);
        assert_eq!(clipboard.poll_image().unwrap(), None);
        fake.local_copy("from host user");
        assert_eq!(clipboard.poll().unwrap().as_deref(), Some("from host user"));
    }

    #[test]
    fn concealed_empty_and_oversized_selections_are_skipped() {
        let fake = Fake::default();
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        fake.local_copy("secret");
        fake.types
            .borrow_mut()
            .push("org.nspasteboard.ConcealedType".to_owned());
        assert_eq!(clipboard.poll().unwrap(), None);
        fake.local_copy("");
        assert_eq!(clipboard.poll().unwrap(), None);
        // Texts above legacy 4 KiB up to 2 MiB are supported by the backend.
        let large = "y".repeat(64 * 1024);
        fake.local_copy(&large);
        assert_eq!(clipboard.poll().unwrap().as_deref(), Some(large.as_str()));
        clipboard.apply_remote_text(&large).unwrap();
        assert_eq!(clipboard.poll().unwrap(), None);

        fake.local_copy(&"x".repeat(MAX_CLIPBOARD_TEXT_LIMIT + 1));
        assert_eq!(clipboard.poll().unwrap(), None);
        assert!(matches!(
            clipboard.apply_remote_text(&"x".repeat(MAX_CLIPBOARD_TEXT_LIMIT + 1)),
            Err(ClipboardError::TooLarge)
        ));
    }

    #[test]
    fn poll_image_converts_tiff_fallback_to_valid_png() {
        let png_src = png();
        let tiff_bytes = objc2::rc::autoreleasepool(|_| {
            let data = objc2_foundation::NSData::with_bytes(&png_src);
            let image = objc2_app_kit::NSImage::initWithData(objc2::AnyThread::alloc(), &data)
                .expect("NSImage from PNG");
            image
                .TIFFRepresentation()
                .expect("TIFF representation")
                .to_vec()
        });

        let fake = Fake::default();
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        *fake.count.borrow_mut() += 1;
        *fake.png.borrow_mut() = None;
        *fake.tiff.borrow_mut() = Some(tiff_bytes);
        *fake.types.borrow_mut() = vec!["public.tiff".to_owned()];

        let converted = clipboard
            .poll_image()
            .unwrap()
            .expect("TIFF should convert to PNG");
        crate::clipboard_image::validate_png(&converted).unwrap();
        // Unchanged change count does not re-emit.
        assert_eq!(clipboard.poll_image().unwrap(), None);
    }

    #[test]
    fn unavailable_pasteboard_degrades_and_seeds_baseline_on_recovery() {
        let fake = Fake::default();
        fake.local_copy("preexisting before session");
        *fake.available.borrow_mut() = false;

        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        assert_eq!(clipboard.poll().unwrap(), None);
        assert_eq!(clipboard.poll_image().unwrap(), None);
        assert!(matches!(
            clipboard.apply_remote_text("remote"),
            Err(ClipboardError::Unavailable)
        ));
        assert!(matches!(
            clipboard.apply_remote_image(&png()),
            Err(ClipboardError::Unavailable)
        ));

        // Pasteboard server returns: first poll seeds baseline without leaking preexisting text.
        *fake.available.borrow_mut() = true;
        assert_eq!(clipboard.poll().unwrap(), None);
        assert_eq!(clipboard.poll_image().unwrap(), None);

        // Subsequent copies flow normally.
        fake.local_copy("fresh copy");
        assert_eq!(clipboard.poll().unwrap().as_deref(), Some("fresh copy"));
    }

    #[test]
    fn rejected_write_reports_unavailable() {
        let fake = Fake {
            reject_writes: true,
            ..Fake::default()
        };
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        assert!(matches!(
            clipboard.apply_remote_text("x"),
            Err(ClipboardError::Unavailable)
        ));
        assert!(matches!(
            clipboard.apply_remote_image(&png()),
            Err(ClipboardError::Unavailable)
        ));
    }

    #[test]
    fn images_round_trip_without_echo() {
        let fake = Fake::default();
        let mut clipboard = MacClipboard::with_pasteboard(&fake);
        let image = png();
        clipboard.apply_remote_image(&image).unwrap();
        assert_eq!(*fake.png.borrow(), Some(image.clone()));
        assert_eq!(clipboard.poll_image().unwrap(), None, "remote image echo");
        assert_eq!(clipboard.poll().unwrap(), None, "image write is not text");

        fake.local_copy("text");
        assert_eq!(clipboard.poll_image().unwrap(), None);
        *fake.count.borrow_mut() += 1;
        *fake.png.borrow_mut() = Some(image.clone());
        assert_eq!(clipboard.poll_image().unwrap(), Some(image));
        assert!(clipboard.apply_remote_image(b"not a png").is_err());
    }

    /// Round-trips through the real general pasteboard, restoring the
    /// developer's text afterwards. Run with `--ignored` in a GUI session.
    #[test]
    #[ignore = "touches the real macOS pasteboard"]
    fn real_pasteboard_round_trip_restores_selection() {
        let saved = GeneralPasteboard.text();
        let mut clipboard = MacClipboard::new();
        let marker = format!("ferryx-rd-host-pasteboard-test-{}", std::process::id());
        clipboard.apply_remote_text(&marker).unwrap();
        let read_back = GeneralPasteboard.text();
        let echoed = clipboard.poll().unwrap();
        if let Some(saved) = saved {
            assert!(GeneralPasteboard.set_text(&saved));
        }
        assert_eq!(read_back.as_deref(), Some(marker.as_str()));
        assert_eq!(echoed, None);
    }

    #[test]
    fn universal_clipboard_promise_is_skipped_without_reading_payload() {
        let fake = Fake::default();
        let mut clipboard = MacClipboard::with_pasteboard(&fake);

        fake.local_copy("from macbook pro");
        fake.types
            .borrow_mut()
            .push("com.apple.is-remote-clipboard".to_owned());
        *fake.png.borrow_mut() = Some(png());

        assert_eq!(clipboard.poll().unwrap(), None);
        assert_eq!(clipboard.poll_image().unwrap(), None);
        assert_eq!(clipboard.read_snapshot().unwrap(), None);
        assert_eq!(
            *fake.payload_reads.borrow(),
            0,
            "Universal Clipboard items must be skipped before calling stringForType/dataForType"
        );
    }

    #[test]
    fn local_only_pasteboard_writes_round_trip_on_unique_pasteboard() {
        let image = png();
        objc2::rc::autoreleasepool(|_| {
            let pasteboard = objc2_app_kit::NSPasteboard::pasteboardWithUniqueName();
            let before = pasteboard.changeCount();
            assert!(set_pasteboard_text_local_only(
                &pasteboard,
                "local-only text"
            ));
            let after_text = pasteboard.changeCount();
            assert!(after_text > before);
            let read_text =
                unsafe { pasteboard.stringForType(objc2_app_kit::NSPasteboardTypeString) }
                    .map(|s| s.to_string());
            assert_eq!(read_text.as_deref(), Some("local-only text"));

            assert!(set_pasteboard_png_local_only(&pasteboard, &image));
            assert!(pasteboard.changeCount() > after_text);
            let read_png = unsafe { pasteboard.dataForType(objc2_app_kit::NSPasteboardTypePNG) }
                .map(|d| d.to_vec());
            assert_eq!(read_png.as_deref(), Some(image.as_slice()));
            pasteboard.clearContents();
        });
    }
}
