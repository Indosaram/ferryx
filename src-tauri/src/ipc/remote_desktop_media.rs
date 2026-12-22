//! Viewer-side audio, cursor framing and synchronous clipboard adapters.
//!
//! Clipboard calls perform OS I/O (bounded subprocesses on Linux). Call them
//! from a std worker thread or a blocking task, never a Tokio reactor thread.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_rd_app::{
    ClipboardDecision, ClipboardError, ClipboardSnapshot, ClipboardSynchronizer, PlatformClipboard,
};
use ferryx_rd_render::{AudioError, AudioQueue, CpalAudioInput, CpalAudioOutput};
use serde::{Deserialize, Serialize};

pub struct RdAudioPlayer {
    queue: AudioQueue,
    output: Option<CpalAudioOutput>,
    device_name: Option<String>,
    unavailable: bool,
    muted: bool,
    volume: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RdAudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
}

pub fn list_audio_output_devices() -> Result<Vec<RdAudioDeviceInfo>, AudioError> {
    let default_name = CpalAudioOutput::default_output_device()
        .ok()
        .and_then(|device| device.name().ok());
    let mut devices = Vec::new();
    for device in CpalAudioOutput::output_devices()? {
        if let Ok(name) = device.name() {
            let is_default = default_name.as_deref() == Some(name.as_str());
            devices.push(RdAudioDeviceInfo { name, is_default });
        }
    }
    Ok(devices)
}

pub fn list_audio_input_devices() -> Result<Vec<RdAudioDeviceInfo>, AudioError> {
    let default_name = CpalAudioInput::default_input_device()
        .ok()
        .and_then(|device| device.name().ok());
    let mut devices = Vec::new();
    for device in CpalAudioInput::input_devices()? {
        if let Ok(name) = device.name() {
            let is_default = default_name.as_deref() == Some(name.as_str());
            devices.push(RdAudioDeviceInfo { name, is_default });
        }
    }
    Ok(devices)
}

impl Default for RdAudioPlayer {
    fn default() -> Self {
        Self {
            queue: AudioQueue::default(),
            output: None,
            device_name: None,
            unavailable: false,
            muted: false,
            volume: 1.0,
        }
    }
}

impl RdAudioPlayer {
    #[cfg(test)]
    pub(crate) fn new_headless_for_test() -> Self {
        Self {
            unavailable: true,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn queued_samples(&self) -> usize {
        self.queue
            .queued_samples()
            .expect("audio queue sample count")
    }

    pub fn push_pcm(&mut self, pcm_f32_le: &[u8]) {
        let selected = self.device_name.clone();
        self.push_pcm_with_start(pcm_f32_le, move |queue| {
            start_output_by_name(queue, selected.as_deref())
        });
    }

    pub fn set_output_device(&mut self, device_name: Option<String>) -> Result<(), AudioError> {
        let normalized = device_name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        let next = start_output_by_name(self.queue.clone(), normalized.as_deref())?;
        self.device_name = normalized;
        self.output = Some(next);
        self.unavailable = false;
        Ok(())
    }

    // The injected starter lets tests exercise the real failure path without
    // probing an OS device. SessionEvent::Audio is already decoded stereo PCM.
    fn push_pcm_with_start(
        &mut self,
        pcm_f32_le: &[u8],
        start: impl FnOnce(AudioQueue) -> Result<CpalAudioOutput, AudioError>,
    ) {
        if self.output.is_none() && !self.unavailable {
            match start(self.queue.clone()) {
                Ok(output) => self.output = Some(output),
                Err(err) => {
                    self.unavailable = true;
                    tracing::warn!(%err, "remote desktop audio output unavailable; continuing without audio");
                }
            }
        }
        if let Err(err) = self.queue.push_pcm_bytes(pcm_f32_le) {
            tracing::warn!(%err, "remote desktop rejected invalid PCM");
        }
    }

    /// How long a sample pushed now waits before the listener hears it: the
    /// queued audio plus the output device's own latency. `None` until a
    /// device is playing.
    pub fn buffered_latency(&self) -> Option<std::time::Duration> {
        let status = self.output.as_ref()?.status().ok()?;
        let frames =
            self.queue.queued_samples().ok()? as u64 / u64::from(ferryx_rd_render::AUDIO_CHANNELS);
        let queued_us = frames * 1_000_000 / u64::from(ferryx_rd_render::AUDIO_SAMPLE_RATE);
        Some(std::time::Duration::from_micros(
            queued_us + u64::from(status.playback_latency_us),
        ))
    }

    pub fn set_audio(&mut self, muted: bool, volume: f32) {
        let clamped = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.queue
            .set_volume(clamped)
            .expect("finite, clamped audio volume");
        self.queue
            .set_muted(muted)
            .expect("setting mute is infallible");
        self.volume = clamped;
        self.muted = muted;
    }

    pub fn stats(&self) -> (bool, u64, u64) {
        (
            self.output.is_some() && !self.unavailable,
            self.queue.underrun_samples().unwrap_or(0),
            self.queue.dropped_samples(),
        )
    }

    /// The mute flag the meta reports back to the renderer.
    pub fn is_muted(&self) -> bool {
        self.muted
    }

    /// The last volume applied, so a mute toggle can preserve it.
    pub fn volume(&self) -> f32 {
        self.volume
    }

    /// The queue this player renders, on whichever output device it uses: the
    /// microphone's echo canceller reads what it played.
    pub fn playback_queue(&self) -> AudioQueue {
        self.queue.clone()
    }

    pub fn stop(&mut self) {
        let _ = self.queue.clear();
        self.output = None;
    }
}

fn start_output_by_name(
    queue: AudioQueue,
    device_name: Option<&str>,
) -> Result<CpalAudioOutput, AudioError> {
    let Some(target) = device_name else {
        return CpalAudioOutput::start(queue);
    };
    let device = CpalAudioOutput::output_devices()?
        .into_iter()
        .find(|candidate| candidate.name().ok().as_deref() == Some(target))
        .ok_or_else(|| AudioError::Device(format!("Audio output device not found: {target}")))?;
    CpalAudioOutput::start_on_device(queue, Some(&device))
}

/// `0x06` on the frame channel; `0x03`-`0x05` belong to the meta, audio and clipboard
/// messages the host toolbars added, so the cursor payload moved past them.
pub const FRAME_KIND_CURSOR: u8 = 0x06;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RdCursorPayload {
    pub x: f32,
    pub y: f32,
    pub cursor_type: u8,
    pub visible: bool,
    pub shape_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rgba_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotspot_x: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotspot_y: Option<u16>,
}

#[derive(Default)]
pub struct RdCursorEncoder {
    last_sent_shape_id: Option<u32>,
}

impl RdCursorEncoder {
    pub fn encode(
        &mut self,
        cursor: &ferryx_rd_app::CursorState,
        shape_lookup: impl FnOnce(u32) -> Option<ferryx_rd_proto::CursorShape>,
    ) -> Vec<u8> {
        // The engine uses zero, not Option, for the legacy/no-shape sentinel.
        let shape_id = (cursor.shape_id != 0).then_some(cursor.shape_id);
        let mut payload = RdCursorPayload {
            x: cursor.x,
            y: cursor.y,
            cursor_type: cursor.cursor_type,
            visible: cursor.x >= 0.0 && cursor.y >= 0.0,
            shape_id,
            rgba_base64: None,
            width: None,
            height: None,
            hotspot_x: None,
            hotspot_y: None,
        };
        if shape_id != self.last_sent_shape_id {
            if let Some(id) = shape_id {
                if let Some(shape) = shape_lookup(id) {
                    payload.rgba_base64 = Some(STANDARD.encode(&shape.rgba));
                    payload.width = Some(shape.width);
                    payload.height = Some(shape.height);
                    payload.hotspot_x = Some(shape.hotspot_x);
                    payload.hotspot_y = Some(shape.hotspot_y);
                    self.last_sent_shape_id = Some(id);
                }
                // Do not mark a cache miss sent: a later update must retry it.
            } else {
                self.last_sent_shape_id = None;
            }
        }
        let mut frame = vec![FRAME_KIND_CURSOR];
        serde_json::to_writer(&mut frame, &payload).expect("cursor payload serializes to JSON");
        frame
    }
}

fn bytes_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

trait PlatformClipboardImage: Send + Sync + 'static {
    fn change_count(&self) -> Option<u64>;
    fn read_png(&self) -> Option<Vec<u8>>;
    fn write_png(&self, png: &[u8]) -> Result<Option<u64>, String>;
}

#[derive(Default)]
struct NoopClipboardImage;

impl PlatformClipboardImage for NoopClipboardImage {
    fn change_count(&self) -> Option<u64> {
        None
    }

    fn read_png(&self) -> Option<Vec<u8>> {
        None
    }

    fn write_png(&self, _png: &[u8]) -> Result<Option<u64>, String> {
        Err("clipboard image backend unavailable".to_owned())
    }
}

/// Reads the current local OS clipboard text (up to the 2 MiB chunked protocol cap).
/// Blocking: invoke via `crate::ipc::run_blocking`.
pub fn read_local_clipboard_text() -> Result<String, ClipboardError> {
    let clipboard = platform::new();
    let snapshot = clipboard.snapshot()?;
    if snapshot.oversized {
        return Err(ClipboardError::Unavailable(
            "Clipboard text exceeds the 2 MiB remote desktop limit".to_owned(),
        ));
    }
    Ok(snapshot.text.unwrap_or_default())
}

/// Writes UTF-8 text to the local OS clipboard.
/// Blocking: invoke via `crate::ipc::run_blocking`.
pub fn write_local_clipboard_text(text: &str) -> Result<(), ClipboardError> {
    let clipboard = platform::new();
    clipboard.set_text(text)?;
    Ok(())
}

pub struct RdClipboardBridge {
    clipboard: Box<dyn PlatformClipboard>,
    image_backend: Box<dyn PlatformClipboardImage>,
    synchronizer: ClipboardSynchronizer,
    last_image_change_count: Option<u64>,
    last_image_hash: Option<u64>,
    has_synced_any: bool,
}

impl Default for RdClipboardBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl RdClipboardBridge {
    /// Blocking: construct and use on a clipboard worker, not a Tokio reactor.
    pub fn new() -> Self {
        Self::with_backends(platform::new(), platform::new_image())
    }

    pub fn with_clipboard(clipboard: impl PlatformClipboard) -> Self {
        Self::with_backends(clipboard, NoopClipboardImage)
    }

    fn with_backends(
        clipboard: impl PlatformClipboard,
        image_backend: impl PlatformClipboardImage,
    ) -> Self {
        let initial_count = match clipboard.snapshot() {
            Ok(snapshot) => snapshot.change_count,
            Err(err) => {
                tracing::debug!(%err, "remote desktop clipboard initially unavailable");
                0
            }
        };
        let initial_image_count = image_backend.change_count().or(Some(initial_count));
        Self {
            clipboard: Box::new(clipboard),
            image_backend: Box::new(image_backend),
            synchronizer: ClipboardSynchronizer::new(initial_count),
            last_image_change_count: initial_image_count,
            last_image_hash: None,
            has_synced_any: false,
        }
    }

    /// Configures the accepted local clipboard text limit based on peer
    /// `Capabilities::CLIPBOARD_TEXT_CHUNK` support (2 MiB vs legacy 4 KiB).
    pub fn set_chunked_text_supported(&mut self, supported: bool) {
        self.synchronizer.set_chunked_text_supported(supported);
    }

    pub fn max_text_bytes(&self) -> usize {
        self.synchronizer.max_text_bytes()
    }

    pub fn apply_remote_text(&mut self, text: &str, allow_clipboard: bool) {
        if !allow_clipboard {
            return;
        }
        let max_bytes = ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize;
        if text.len() > max_bytes {
            tracing::warn!("remote desktop clipboard text exceeds the 2 MiB protocol limit");
            return;
        }
        match self.clipboard.set_text(text) {
            Ok(change_count) => {
                self.synchronizer.record_remote_write(text, change_count);
                self.last_image_change_count = Some(change_count);
                self.last_image_hash = None;
                self.has_synced_any = true;
            }
            Err(err) => tracing::debug!(%err, "remote desktop clipboard write unavailable"),
        }
    }

    pub fn apply_remote_image(&mut self, png: &[u8], allow_clipboard: bool) -> Result<(), String> {
        if !allow_clipboard {
            return Ok(());
        }
        if !png.starts_with(ferryx_rd_proto::PNG_SIGNATURE)
            || png.len() > ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize
        {
            return Err("Invalid or oversized PNG clipboard image".to_owned());
        }
        let change_count = self.image_backend.write_png(png)?;
        let count = change_count.or_else(|| self.clipboard.snapshot().ok().map(|s| s.change_count));
        if let Some(count) = count {
            self.synchronizer.record_remote_write("", count);
            self.last_image_change_count = Some(count);
        }
        self.last_image_hash = Some(bytes_hash(png));
        self.has_synced_any = true;
        Ok(())
    }

    /// Suppresses the next auto-sync send when the local pasteboard still holds `text`
    /// right after an explicit manual send.
    pub fn record_local_send(&mut self, text: &str) {
        let snapshot = match self.clipboard.snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::debug!(%err, "remote desktop clipboard read unavailable");
                return;
            }
        };
        if snapshot.text.as_deref() == Some(text) {
            self.synchronizer
                .record_remote_write(text, snapshot.change_count);
            self.last_image_change_count = Some(snapshot.change_count);
            self.has_synced_any = true;
        }
    }

    /// Suppresses echoing a manually sent local image back on the next poll.
    pub fn record_local_image_send(&mut self, png: &[u8]) {
        if let Some(count) = self.image_backend.change_count() {
            self.last_image_change_count = Some(count);
        }
        self.last_image_hash = Some(bytes_hash(png));
        self.has_synced_any = true;
    }

    pub fn mark_image_change_count_seen(&mut self) {
        if let Some(count) = self.image_backend.change_count() {
            self.last_image_change_count = Some(count);
        }
    }

    pub fn poll_local_text_decision(&mut self, allow_clipboard: bool) -> ClipboardDecision {
        if !allow_clipboard {
            return ClipboardDecision::Unchanged;
        }
        let snapshot = match self.clipboard.snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::debug!(%err, "remote desktop clipboard read unavailable");
                return ClipboardDecision::Unchanged;
            }
        };
        let decision = self.synchronizer.poll_snapshot(&snapshot);
        if matches!(
            decision,
            ClipboardDecision::Send(_) | ClipboardDecision::Oversized
        ) {
            self.has_synced_any = true;
        }
        decision
    }

    /// Like [`Self::poll_local_text_decision`], but on the first explicit paste in a session
    /// (before any local or remote clipboard transfer has occurred) also flushes the local
    /// text copied prior to connecting.
    pub fn poll_local_text_for_paste(&mut self, allow_clipboard: bool) -> ClipboardDecision {
        let decision = self.poll_local_text_decision(allow_clipboard);
        if !allow_clipboard
            || !matches!(decision, ClipboardDecision::Unchanged)
            || self.has_synced_any
        {
            return decision;
        }
        let snapshot = match self.clipboard.snapshot() {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::debug!(%err, "remote desktop pre-connect clipboard read unavailable");
                return ClipboardDecision::Unchanged;
            }
        };
        if snapshot
            .types
            .iter()
            .any(|kind| ferryx_rd_app::CONCEALED_CLIPBOARD_TYPES.contains(&kind.as_str()))
        {
            return ClipboardDecision::Unchanged;
        }
        if snapshot.oversized {
            self.has_synced_any = true;
            return ClipboardDecision::Oversized;
        }
        let Some(text) = snapshot.text.filter(|t| !t.is_empty()) else {
            return ClipboardDecision::Unchanged;
        };
        self.has_synced_any = true;
        if text.len() > self.synchronizer.max_text_bytes() {
            return ClipboardDecision::Oversized;
        }
        ClipboardDecision::Send(text)
    }

    pub fn poll_local_text(&mut self, allow_clipboard: bool) -> Option<String> {
        match self.poll_local_text_decision(allow_clipboard) {
            ClipboardDecision::Send(text) => Some(text),
            _ => None,
        }
    }

    pub fn poll_local_image(&mut self, allow_clipboard: bool) -> Option<Vec<u8>> {
        if !allow_clipboard {
            return None;
        }
        if let Some(count) = self.image_backend.change_count() {
            if self.last_image_change_count == Some(count) {
                return None;
            }
            self.last_image_change_count = Some(count);
        }
        let Some(png) = self.image_backend.read_png() else {
            self.last_image_hash = None;
            return None;
        };
        if !png.starts_with(ferryx_rd_proto::PNG_SIGNATURE)
            || png.len() > ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize
        {
            return None;
        }
        let hash = bytes_hash(&png);
        if self.last_image_hash == Some(hash) {
            return None;
        }
        self.last_image_hash = Some(hash);
        self.has_synced_any = true;
        Some(png)
    }

    /// Like [`Self::poll_local_image`], but on the first explicit paste in a session also
    /// flushes a local PNG/image copied prior to connecting.
    pub fn poll_local_image_for_paste(&mut self, allow_clipboard: bool) -> Option<Vec<u8>> {
        if let Some(png) = self.poll_local_image(allow_clipboard) {
            return Some(png);
        }
        if !allow_clipboard || self.has_synced_any {
            return None;
        }
        let png = self.image_backend.read_png()?;
        if !png.starts_with(ferryx_rd_proto::PNG_SIGNATURE)
            || png.len() > ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize
        {
            return None;
        }
        if let Some(count) = self.image_backend.change_count() {
            self.last_image_change_count = Some(count);
        }
        self.last_image_hash = Some(bytes_hash(&png));
        self.has_synced_any = true;
        Some(png)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypePNG,
        NSPasteboardTypeString,
    };
    use objc2_foundation::{NSData, NSDictionary, NSString};

    #[derive(Debug, Default, Clone, Copy)]
    pub struct Clipboard;

    #[derive(Debug, Default, Clone, Copy)]
    pub struct ImageClipboard;

    pub(super) fn new() -> Clipboard {
        Clipboard
    }

    pub(super) fn new_image() -> ImageClipboard {
        ImageClipboard
    }

    fn pasteboard_is_concealed(pasteboard: &NSPasteboard) -> bool {
        pasteboard.types().is_some_and(|types| {
            types.iter().any(|ty| {
                let ty = ty.to_string();
                ferryx_rd_app::CONCEALED_CLIPBOARD_TYPES.contains(&ty.as_str())
            })
        })
    }

    impl PlatformClipboard for Clipboard {
        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            objc2::rc::autoreleasepool(|_| {
                let pasteboard = NSPasteboard::generalPasteboard();
                let change_count = pasteboard.changeCount() as u64;
                let types: Vec<String> = pasteboard
                    .types()
                    .map(|types| types.iter().map(|ty| ty.to_string()).collect())
                    .unwrap_or_default();
                let raw_text = unsafe { pasteboard.stringForType(NSPasteboardTypeString) }
                    .map(|text| text.to_string());
                let max_bytes = ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize;
                let (text, oversized) = match raw_text {
                    Some(text) if text.len() > max_bytes => (None, true),
                    other => (other, false),
                };
                Ok(ClipboardSnapshot {
                    change_count,
                    text,
                    types,
                    oversized,
                })
            })
        }

        fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
            objc2::rc::autoreleasepool(|_| {
                let pasteboard = NSPasteboard::generalPasteboard();
                let text = NSString::from_str(text);
                unsafe {
                    pasteboard.clearContents();
                    if !pasteboard.setString_forType(&text, NSPasteboardTypeString) {
                        return Err(ClipboardError::Unavailable(
                            "AppKit rejected the string write".to_owned(),
                        ));
                    }
                    Ok(pasteboard.changeCount() as u64)
                }
            })
        }
    }

    impl PlatformClipboardImage for ImageClipboard {
        fn change_count(&self) -> Option<u64> {
            objc2::rc::autoreleasepool(|_| {
                Some(NSPasteboard::generalPasteboard().changeCount() as u64)
            })
        }

        fn read_png(&self) -> Option<Vec<u8>> {
            objc2::rc::autoreleasepool(|_| {
                let pasteboard = NSPasteboard::generalPasteboard();
                if pasteboard_is_concealed(&pasteboard) {
                    return None;
                }
                let max_bytes = ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize;
                // Prefer direct PNG bytes without re-encoding.
                if let Some(data) = unsafe { pasteboard.dataForType(NSPasteboardTypePNG) } {
                    let bytes = data.to_vec();
                    if bytes.starts_with(ferryx_rd_proto::PNG_SIGNATURE) && bytes.len() <= max_bytes
                    {
                        return Some(bytes);
                    }
                }
                // AppKit apps (Preview, Keynote, Safari, etc.) commonly publish TIFF or other
                // ImageIO still formats; decode via NSBitmapImageRep and re-encode as PNG.
                for uti in [
                    "public.tiff",
                    "public.jpeg",
                    "com.compuserve.gif",
                    "org.webmproject.webp",
                    "public.heic",
                    "public.heif",
                    "com.microsoft.bmp",
                ] {
                    let ty = NSString::from_str(uti);
                    let Some(raw) = pasteboard.dataForType(&ty) else {
                        continue;
                    };
                    if raw.is_empty() {
                        continue;
                    }
                    let Some(rep) = NSBitmapImageRep::imageRepWithData(&raw) else {
                        continue;
                    };
                    let png = unsafe {
                        rep.representationUsingType_properties(
                            NSBitmapImageFileType::PNG,
                            &NSDictionary::new(),
                        )
                    };
                    if let Some(png) = png {
                        let bytes = png.to_vec();
                        if bytes.starts_with(ferryx_rd_proto::PNG_SIGNATURE)
                            && bytes.len() <= max_bytes
                        {
                            return Some(bytes);
                        }
                    }
                }
                None
            })
        }

        fn write_png(&self, png: &[u8]) -> Result<Option<u64>, String> {
            if !png.starts_with(ferryx_rd_proto::PNG_SIGNATURE) {
                return Err("Invalid PNG image bytes".to_owned());
            }
            objc2::rc::autoreleasepool(|_| {
                let pasteboard = NSPasteboard::generalPasteboard();
                let data = NSData::with_bytes(png);
                pasteboard.clearContents();
                let ok = unsafe { pasteboard.setData_forType(Some(&data), NSPasteboardTypePNG) };
                if ok {
                    Ok(Some(pasteboard.changeCount() as u64))
                } else {
                    Err("macOS pasteboard rejected PNG image data".to_owned())
                }
            })
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::time::Duration;
    use windows_sys::Win32::{
        Foundation::{GlobalFree, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
                IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
                SetClipboardData,
            },
            Memory::{GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE},
        },
        UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE},
    };

    const CF_UNICODETEXT: u32 = 13;
    const OPEN_CLIPBOARD_RETRIES: usize = 10;
    const OPEN_CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(5);

    #[derive(Default)]
    pub struct Clipboard;

    #[derive(Default)]
    pub struct ImageClipboard;

    pub(super) fn new() -> Clipboard {
        Clipboard
    }

    pub(super) fn new_image() -> ImageClipboard {
        ImageClipboard
    }

    struct ClipboardCloseGuard;

    impl Drop for ClipboardCloseGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    struct MessageWindowGuard(HWND);

    impl MessageWindowGuard {
        fn create() -> Option<Self> {
            let class_name: [u16; 7] = [
                'S' as u16, 'T' as u16, 'A' as u16, 'T' as u16, 'I' as u16, 'C' as u16, 0,
            ];
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    std::ptr::null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            (!hwnd.is_null()).then_some(Self(hwnd))
        }
    }

    impl Drop for MessageWindowGuard {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    struct OpenGuard {
        // Declared first so CloseClipboard always runs before DestroyWindow.
        _clipboard: ClipboardCloseGuard,
        _window: Option<MessageWindowGuard>,
    }

    impl OpenGuard {
        fn open_with_retry(
            hwnd: HWND,
            window: Option<MessageWindowGuard>,
        ) -> Result<Self, ClipboardError> {
            for attempt in 0..OPEN_CLIPBOARD_RETRIES {
                if unsafe { OpenClipboard(hwnd) } != 0 {
                    return Ok(Self {
                        _clipboard: ClipboardCloseGuard,
                        _window: window,
                    });
                }
                if attempt + 1 < OPEN_CLIPBOARD_RETRIES {
                    std::thread::sleep(OPEN_CLIPBOARD_RETRY_DELAY);
                }
            }
            Err(unavailable("OpenClipboard failed after retries"))
        }

        fn open_for_read() -> Result<Self, ClipboardError> {
            Self::open_with_retry(std::ptr::null_mut(), None)
        }

        fn open_for_write() -> Result<Self, ClipboardError> {
            // Dedicated HWND_MESSAGE window owns EmptyClipboard/SetClipboardData cleanly
            // without borrowing GetDesktopWindow().
            let window = MessageWindowGuard::create();
            let hwnd = window.as_ref().map_or(std::ptr::null_mut(), |w| w.0);
            Self::open_with_retry(hwnd, window)
        }
    }

    fn unavailable(message: &str) -> ClipboardError {
        ClipboardError::Unavailable(message.to_owned())
    }

    impl PlatformClipboard for Clipboard {
        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            let _guard = OpenGuard::open_for_read()?;
            let change_count = unsafe { GetClipboardSequenceNumber() } as u64;
            if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } == 0 {
                return Ok(ClipboardSnapshot {
                    change_count,
                    ..Default::default()
                });
            }
            unsafe {
                let handle = GetClipboardData(CF_UNICODETEXT);
                if handle.is_null() {
                    return Ok(ClipboardSnapshot {
                        change_count,
                        ..Default::default()
                    });
                }
                let units = GlobalSize(handle) / std::mem::size_of::<u16>();
                if units == 0 {
                    return Ok(ClipboardSnapshot {
                        change_count,
                        ..Default::default()
                    });
                }
                let ptr = GlobalLock(handle) as *const u16;
                if ptr.is_null() {
                    return Ok(ClipboardSnapshot {
                        change_count,
                        ..Default::default()
                    });
                }
                let max_bytes = ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize;
                // Bound scanning even if another process supplied malformed or huge data.
                let limit = units.min(max_bytes + 1);
                let slice = std::slice::from_raw_parts(ptr, limit);
                let end = slice.iter().position(|unit| *unit == 0);
                let decoded = end.map(|end| String::from_utf16(&slice[..end]));
                GlobalUnlock(handle);
                // Always return Ok with `change_count` so callers advance sequence state
                // instead of looping forever on oversized or non-UTF-16 clipboard entries.
                match decoded {
                    None => Ok(ClipboardSnapshot {
                        change_count,
                        text: None,
                        types: Vec::new(),
                        oversized: true,
                    }),
                    Some(Ok(text)) if text.len() > max_bytes => Ok(ClipboardSnapshot {
                        change_count,
                        text: None,
                        types: Vec::new(),
                        oversized: true,
                    }),
                    Some(Ok(text)) => Ok(ClipboardSnapshot {
                        change_count,
                        text: Some(text),
                        types: Vec::new(),
                        oversized: false,
                    }),
                    Some(Err(_)) => Ok(ClipboardSnapshot {
                        change_count,
                        text: None,
                        types: Vec::new(),
                        oversized: false,
                    }),
                }
            }
        }

        fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
            if text.contains('\0') {
                return Err(unavailable("clipboard text contains NUL"));
            }
            let _guard = OpenGuard::open_for_write()?;
            let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                let handle = GlobalAlloc(GMEM_MOVEABLE, units.len() * std::mem::size_of::<u16>());
                if handle.is_null() {
                    return Err(unavailable("GlobalAlloc failed"));
                }
                let ptr = GlobalLock(handle) as *mut u16;
                if ptr.is_null() {
                    GlobalFree(handle);
                    return Err(unavailable("GlobalLock failed"));
                }
                std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
                GlobalUnlock(handle);
                if EmptyClipboard() == 0 || SetClipboardData(CF_UNICODETEXT, handle).is_null() {
                    GlobalFree(handle);
                    return Err(unavailable("Windows rejected clipboard text"));
                }
                // SetClipboardData transferred allocation ownership to Windows.
                Ok(GetClipboardSequenceNumber() as u64)
            }
        }
    }

    impl PlatformClipboardImage for ImageClipboard {
        fn change_count(&self) -> Option<u64> {
            Some(unsafe { GetClipboardSequenceNumber() } as u64)
        }

        fn read_png(&self) -> Option<Vec<u8>> {
            let image = crate::clipboard_image::read_clipboard_image()?;
            let png = crate::clipboard_image::ensure_png_bytes(&image.bytes).ok()?;
            (png.len() <= ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize).then_some(png)
        }

        fn write_png(&self, png: &[u8]) -> Result<Option<u64>, String> {
            if !png.starts_with(ferryx_rd_proto::PNG_SIGNATURE) {
                return Err("Invalid PNG image bytes".to_owned());
            }
            let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
            let format = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
            if format == 0 {
                return Err("Failed to register Windows PNG clipboard format".to_owned());
            }
            let _guard = OpenGuard::open_for_write().map_err(|err| err.to_string())?;
            unsafe {
                if EmptyClipboard() == 0 {
                    return Err("EmptyClipboard failed".to_owned());
                }
                let handle = GlobalAlloc(GMEM_MOVEABLE, png.len());
                if handle.is_null() {
                    return Err("GlobalAlloc failed".to_owned());
                }
                let dst = GlobalLock(handle) as *mut u8;
                if dst.is_null() {
                    GlobalFree(handle);
                    return Err("GlobalLock failed".to_owned());
                }
                std::ptr::copy_nonoverlapping(png.as_ptr(), dst, png.len());
                GlobalUnlock(handle);
                if SetClipboardData(format, handle).is_null() {
                    GlobalFree(handle);
                    return Err("Windows rejected PNG clipboard image".to_owned());
                }
                Ok(Some(GetClipboardSequenceNumber() as u64))
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::{
        env,
        io::{Read, Write},
        os::{fd::AsRawFd, unix::fs::PermissionsExt},
        process::{Child, Command, Stdio},
        sync::Mutex,
        time::{Duration, Instant},
    };

    #[derive(PartialEq, Eq, Default)]
    enum ObservedText {
        #[default]
        None,
        Text(String),
        Oversized,
    }

    #[derive(Default)]
    pub struct Clipboard {
        observed: Mutex<(u64, ObservedText)>,
    }

    #[derive(Default)]
    pub struct ImageClipboard;

    pub(super) fn new() -> Clipboard {
        Clipboard {
            observed: Mutex::new((0, ObservedText::None)),
        }
    }

    pub(super) fn new_image() -> ImageClipboard {
        ImageClipboard
    }

    #[derive(Clone, Copy)]
    enum Backend {
        Wayland,
        X11,
    }

    enum CommandError {
        Oversized,
        Other(ClipboardError),
    }

    fn unavailable(message: impl ToString) -> ClipboardError {
        ClipboardError::Unavailable(message.to_string())
    }

    fn installed(name: &str) -> bool {
        env::var_os("PATH").is_some_and(|path| {
            env::split_paths(&path).any(|dir| {
                dir.join(name)
                    .metadata()
                    .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            })
        })
    }

    fn has_non_blank_env(name: &str) -> bool {
        env::var_os(name).is_some_and(|value| {
            value
                .to_str()
                .map_or(!value.is_empty(), |s| !s.trim().is_empty())
        })
    }

    fn backend() -> Result<Backend, ClipboardError> {
        if has_non_blank_env("WAYLAND_DISPLAY") && installed("wl-copy") && installed("wl-paste") {
            Ok(Backend::Wayland)
        } else if has_non_blank_env("DISPLAY") && installed("xclip") {
            Ok(Backend::X11)
        } else {
            Err(unavailable(
                "install wl-clipboard for Wayland or xclip for X11 clipboard support",
            ))
        }
    }

    // Kill/reap on every error, including pipe setup and I/O failures.
    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if !matches!(self.0.try_wait(), Ok(Some(_))) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    fn nonblocking(fd: i32) -> Result<(), ClipboardError> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(unavailable(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Bound stdin, stdout and process exit by one deadline. Do not wait for
    /// inherited pipes after exit: wl-copy/xclip fork selection-owner daemons.
    fn command(
        program: &str,
        args: &[&str],
        input: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<u8>, CommandError> {
        let mut child = ChildGuard(
            Command::new(program)
                .args(args)
                .stdin(if input.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(if input.is_some() {
                    Stdio::null()
                } else {
                    Stdio::piped()
                })
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| CommandError::Other(unavailable(err)))?,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stdin = child.0.stdin.take();
        let mut stdout = child.0.stdout.take();
        if let Some(pipe) = &stdin {
            nonblocking(pipe.as_raw_fd()).map_err(CommandError::Other)?;
        }
        if let Some(pipe) = &stdout {
            nonblocking(pipe.as_raw_fd()).map_err(CommandError::Other)?;
        }
        let mut offset = 0;
        let mut bytes = Vec::new();
        let mut eof = input.is_some();
        loop {
            if Instant::now() >= deadline {
                return Err(CommandError::Other(unavailable(
                    "clipboard command timed out",
                )));
            }
            if let Some(pipe) = stdin.as_mut() {
                let input = input.expect("stdin exists only for writes");
                match pipe.write(&input[offset..]) {
                    Ok(0) if offset < input.len() => {
                        return Err(CommandError::Other(unavailable("clipboard stdin closed")));
                    }
                    Ok(count) => offset += count,
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(err) => return Err(CommandError::Other(unavailable(err))),
                }
                if offset == input.len() {
                    stdin = None;
                }
            }
            if let Some(pipe) = stdout.as_mut() {
                let mut chunk = [0; 16 * 1024];
                match pipe.read(&mut chunk) {
                    Ok(0) => {
                        eof = true;
                        stdout = None;
                    }
                    Ok(count) => {
                        bytes.extend_from_slice(&chunk[..count]);
                        if bytes.len() > limit {
                            return Err(CommandError::Oversized);
                        }
                        // Drain available output before waiting for more.
                        continue;
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(err) => return Err(CommandError::Other(unavailable(err))),
                }
            }
            if let Some(status) = child
                .0
                .try_wait()
                .map_err(|err| CommandError::Other(unavailable(err)))?
            {
                if !status.success() || stdin.is_some() {
                    return Err(CommandError::Other(unavailable(format!(
                        "{program} failed: {status}"
                    ))));
                }
                if eof {
                    return Ok(bytes);
                }
            }
            let mut fds = Vec::new();
            if let Some(pipe) = &stdin {
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                });
            }
            if let Some(pipe) = &stdout {
                fds.push(libc::pollfd {
                    fd: pipe.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(20) as i32;
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(CommandError::Other(unavailable(err)));
                }
            }
        }
    }

    impl Clipboard {
        fn observe(&self, state: ObservedText) -> Result<u64, ClipboardError> {
            let mut observed = self.observed.lock().map_err(unavailable)?;
            if observed.1 != state {
                observed.0 = observed.0.wrapping_add(1);
                observed.1 = state;
            }
            Ok(observed.0)
        }
    }

    impl PlatformClipboard for Clipboard {
        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            let max_bytes = ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize;
            let mut types = Vec::new();
            let result =
                match backend()? {
                    Backend::Wayland => {
                        let listed = command("wl-paste", &["--list-types"], None, 64 * 1024)
                            .map_err(|err| match err {
                                CommandError::Oversized => {
                                    unavailable("wl-paste type list oversized")
                                }
                                CommandError::Other(err) => err,
                            })?;
                        types = String::from_utf8(listed)
                            .map_err(unavailable)?
                            .lines()
                            .map(str::to_owned)
                            .collect();
                        if types.iter().any(|ty| {
                            ferryx_rd_app::CONCEALED_CLIPBOARD_TYPES.contains(&ty.as_str())
                        }) {
                            return Ok(ClipboardSnapshot {
                                change_count: self.observe(ObservedText::None)?,
                                text: None,
                                types,
                                oversized: false,
                            });
                        }
                        command(
                            "wl-paste",
                            &["--no-newline", "--type", "text/plain;charset=utf-8"],
                            None,
                            max_bytes,
                        )
                        .or_else(|err| match err {
                            CommandError::Oversized => Err(CommandError::Oversized),
                            CommandError::Other(_) => command(
                                "wl-paste",
                                &["--no-newline", "--type", "text/plain"],
                                None,
                                max_bytes,
                            ),
                        })
                    }
                    Backend::X11 => command(
                        "xclip",
                        &["-selection", "clipboard", "-out"],
                        None,
                        max_bytes,
                    ),
                };
            match result {
                Ok(bytes) => {
                    let text = String::from_utf8(bytes).map_err(unavailable)?;
                    let change_count = self.observe(ObservedText::Text(text.clone()))?;
                    Ok(ClipboardSnapshot {
                        change_count,
                        text: Some(text),
                        types,
                        oversized: false,
                    })
                }
                Err(CommandError::Oversized) => {
                    let change_count = self.observe(ObservedText::Oversized)?;
                    Ok(ClipboardSnapshot {
                        change_count,
                        text: None,
                        types,
                        oversized: true,
                    })
                }
                Err(CommandError::Other(err)) => Err(err),
            }
        }

        fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
            let result = match backend()? {
                Backend::Wayland => command(
                    "wl-copy",
                    &["--type", "text/plain;charset=utf-8"],
                    Some(text.as_bytes()),
                    0,
                ),
                Backend::X11 => command(
                    "xclip",
                    &["-selection", "clipboard", "-in"],
                    Some(text.as_bytes()),
                    0,
                ),
            };
            result.map_err(|err| match err {
                CommandError::Oversized => unavailable("clipboard write output oversized"),
                CommandError::Other(err) => err,
            })?;
            self.observe(ObservedText::Text(text.to_owned()))
        }
    }

    impl PlatformClipboardImage for ImageClipboard {
        fn change_count(&self) -> Option<u64> {
            None
        }

        fn read_png(&self) -> Option<Vec<u8>> {
            let max_bytes = ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize;
            match backend().ok()? {
                Backend::Wayland => {
                    let listed = command("wl-paste", &["--list-types"], None, 64 * 1024).ok()?;
                    let types = String::from_utf8(listed).ok()?;
                    let lines: Vec<&str> = types.lines().map(str::trim).collect();
                    if lines
                        .iter()
                        .any(|ty| ferryx_rd_app::CONCEALED_CLIPBOARD_TYPES.contains(ty))
                    {
                        return None;
                    }
                    if !lines.contains(&"image/png") {
                        return None;
                    }
                    let png =
                        command("wl-paste", &["--type", "image/png"], None, max_bytes).ok()?;
                    png.starts_with(ferryx_rd_proto::PNG_SIGNATURE)
                        .then_some(png)
                }
                Backend::X11 => {
                    let targets = command(
                        "xclip",
                        &["-selection", "clipboard", "-t", "TARGETS", "-o"],
                        None,
                        64 * 1024,
                    )
                    .ok()?;
                    let targets = String::from_utf8(targets).ok()?;
                    if !targets.lines().any(|line| line.trim() == "image/png") {
                        return None;
                    }
                    let png = command(
                        "xclip",
                        &["-selection", "clipboard", "-t", "image/png", "-o"],
                        None,
                        max_bytes,
                    )
                    .ok()?;
                    png.starts_with(ferryx_rd_proto::PNG_SIGNATURE)
                        .then_some(png)
                }
            }
        }

        fn write_png(&self, png: &[u8]) -> Result<Option<u64>, String> {
            if !png.starts_with(ferryx_rd_proto::PNG_SIGNATURE) {
                return Err("Invalid PNG image bytes".to_owned());
            }
            let result = match backend().map_err(|err| err.to_string())? {
                Backend::Wayland => command("wl-copy", &["--type", "image/png"], Some(png), 0),
                Backend::X11 => command(
                    "xclip",
                    &["-selection", "clipboard", "-t", "image/png", "-i"],
                    Some(png),
                    0,
                ),
            };
            result.map(|_| None).map_err(|err| match err {
                CommandError::Oversized => "clipboard image write output oversized".to_owned(),
                CommandError::Other(err) => err.to_string(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn pcm(samples: &[f32]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    fn headless_player() -> RdAudioPlayer {
        RdAudioPlayer {
            unavailable: true,
            ..RdAudioPlayer::default()
        }
    }

    #[test]
    fn decoded_pcm_is_queued_without_opening_hardware() {
        let mut player = headless_player();
        player.push_pcm(&pcm(&[0.25, -0.5, 0.75, -1.0]));
        assert_eq!(player.queue.queued_samples().unwrap(), 4);
        let mut output = [0.0; 4];
        assert_eq!(player.queue.drain_into(&mut output).unwrap(), 4);
        assert_eq!(output, [0.25, -0.5, 0.75, -1.0]);
    }

    #[test]
    fn audio_controls_clamp_before_setting_the_queue() {
        let mut player = headless_player();
        player.set_audio(false, 1.5);
        assert_eq!(player.volume, 1.0);
        assert!(!player.muted);
        player.push_pcm(&pcm(&[1.0, -1.0]));
        let mut output = [0.0; 2];
        player.queue.drain_into(&mut output).unwrap();
        assert_eq!(output, [1.0, -1.0]);

        player.set_audio(true, -0.5);
        assert_eq!(player.volume, 0.0);
        assert!(player.muted);
        player.push_pcm(&pcm(&[1.0, -1.0]));
        player.queue.drain_into(&mut output).unwrap();
        assert_eq!(output, [0.0; 2]);

        // Test mute separately from zero gain: muted playback still consumes PCM.
        player.set_audio(true, 1.0);
        player.push_pcm(&pcm(&[1.0, -1.0]));
        assert_eq!(player.queue.drain_into(&mut output).unwrap(), 2);
        assert_eq!(output, [0.0; 2]);
        assert_eq!(player.queue.queued_samples().unwrap(), 0);
    }

    #[test]
    fn nonfinite_volume_is_silenced() {
        let mut player = headless_player();
        for volume in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            player.set_audio(false, volume);
            assert_eq!(player.volume, 0.0);
            player.push_pcm(&pcm(&[1.0, 1.0]));
            let mut output = [1.0; 2];
            player.queue.drain_into(&mut output).unwrap();
            assert_eq!(output, [0.0; 2]);
        }
    }

    #[test]
    fn failed_device_start_is_latched_without_losing_pcm() {
        let mut player = RdAudioPlayer::default();
        let bytes = pcm(&[0.5, -0.5]);
        let mut attempts = 0;
        player.push_pcm_with_start(&bytes, |_| {
            attempts += 1;
            Err(ferryx_rd_render::AudioError::NoOutputDevice)
        });
        assert_eq!(attempts, 1);
        assert!(player.unavailable);
        assert!(player.output.is_none());
        player.push_pcm_with_start(&bytes, |_| panic!("device start must not be retried"));
        assert_eq!(player.queue.queued_samples().unwrap(), 4);
        assert_eq!(player.stats(), (false, 0, 0));
    }

    #[test]
    fn stop_clears_pcm_and_preserves_failure_latch() {
        let mut player = headless_player();
        player.push_pcm(&pcm(&[0.5, -0.5]));
        player.stop();
        assert_eq!(player.queue.queued_samples().unwrap(), 0);
        assert!(player.output.is_none());
        assert!(player.unavailable);
    }

    fn shape(shape_id: u32, rgba: [u8; 4]) -> ferryx_rd_proto::CursorShape {
        ferryx_rd_proto::CursorShape {
            shape_id,
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: rgba.to_vec(),
        }
    }

    fn decode_cursor(frame: &[u8]) -> serde_json::Value {
        assert_eq!(frame[0], FRAME_KIND_CURSOR);
        serde_json::from_slice(&frame[1..]).unwrap()
    }

    #[test]
    fn cursor_images_are_framed_and_deduplicated_by_shape_id() {
        let mut encoder = RdCursorEncoder::default();
        let mut cursor = ferryx_rd_app::CursorState {
            x: 0.25,
            y: 0.75,
            cursor_type: 0,
            shape_id: 7,
        };
        let first = decode_cursor(&encoder.encode(&cursor, |id| Some(shape(id, [1, 2, 3, 255]))));
        assert_eq!(first["shapeId"], 7);
        assert_eq!(first["rgbaBase64"], "AQID/w==");
        assert_eq!(first["width"], 1);
        assert_eq!(first["height"], 1);
        assert_eq!(first["hotspotX"], 0);
        assert_eq!(first["hotspotY"], 0);
        assert_eq!(first["visible"], true);
        let second = decode_cursor(&encoder.encode(&cursor, |_| panic!("shape already sent")));
        assert!(second.get("rgbaBase64").is_none());
        assert!(second.get("width").is_none());
        assert!(second.get("hotspotX").is_none());
        cursor.shape_id = 8;
        let third = decode_cursor(&encoder.encode(&cursor, |id| Some(shape(id, [4, 5, 6, 255]))));
        assert_eq!(third["shapeId"], 8);
        assert_eq!(third["rgbaBase64"], "BAUG/w==");
    }

    #[test]
    fn missing_shapes_are_retried_when_the_cache_catches_up() {
        let mut encoder = RdCursorEncoder::default();
        let cursor = ferryx_rd_app::CursorState {
            shape_id: 7,
            ..Default::default()
        };
        let missing = decode_cursor(&encoder.encode(&cursor, |_| None));
        assert!(missing.get("rgbaBase64").is_none());
        let available = decode_cursor(&encoder.encode(&cursor, |id| Some(shape(id, [0; 4]))));
        assert_eq!(available["rgbaBase64"], "AAAAAA==");
    }

    #[test]
    fn legacy_cursor_has_no_shape_and_hidden_sentinel_is_invisible() {
        let mut encoder = RdCursorEncoder::default();
        let frame = encoder.encode(&ferryx_rd_app::CursorState::default(), |_| {
            panic!("no shape")
        });
        let payload: RdCursorPayload = serde_json::from_slice(&frame[1..]).unwrap();
        assert_eq!(payload.shape_id, None);
        assert!(!payload.visible);
    }

    #[derive(Clone, Default)]
    struct MockClipboard {
        state: Arc<Mutex<(ClipboardSnapshot, usize)>>,
    }

    impl PlatformClipboard for MockClipboard {
        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            Ok(self.state.lock().unwrap().0.clone())
        }

        fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
            let mut state = self.state.lock().unwrap();
            state.0.change_count += 1;
            state.0.text = Some(text.to_owned());
            state.1 += 1;
            Ok(state.0.change_count)
        }
    }

    #[test]
    fn clipboard_remote_echo_is_suppressed_but_local_changes_are_sent() {
        let clipboard = MockClipboard::default();
        let mut bridge = RdClipboardBridge::with_clipboard(clipboard.clone());
        bridge.apply_remote_text("hello", true);
        assert_eq!(clipboard.state.lock().unwrap().1, 1);
        assert_eq!(bridge.poll_local_text(true), None);
        assert_eq!(bridge.poll_local_text(true), None);
        clipboard.set_text("world").unwrap();
        assert_eq!(bridge.poll_local_text(true), Some("world".to_owned()));
        assert_eq!(bridge.poll_local_text(true), None);
    }

    #[test]
    fn clipboard_permission_denial_does_not_write_or_consume_changes() {
        let clipboard = MockClipboard::default();
        let mut bridge = RdClipboardBridge::with_clipboard(clipboard.clone());
        bridge.apply_remote_text("x", false);
        assert_eq!(clipboard.state.lock().unwrap().1, 0);
        assert_eq!(clipboard.snapshot().unwrap().text, None);
        clipboard.set_text("world").unwrap();
        assert_eq!(bridge.poll_local_text(false), None);
        assert_eq!(bridge.poll_local_text(true), Some("world".to_owned()));
    }

    #[test]
    fn clipboard_record_local_send_suppresses_matching_snapshot_only() {
        let clipboard = MockClipboard::default();
        let mut bridge = RdClipboardBridge::with_clipboard(clipboard.clone());
        clipboard.set_text("manual").unwrap();
        bridge.record_local_send("manual");
        assert_eq!(bridge.poll_local_text(true), None);
        assert_eq!(bridge.poll_local_text(true), None);

        clipboard.set_text("fresh").unwrap();
        bridge.record_local_send("different");
        assert_eq!(bridge.poll_local_text(true), Some("fresh".to_owned()));
        assert_eq!(bridge.poll_local_text(true), None);
    }

    #[test]
    fn clipboard_chunked_limit_reports_oversized_once_per_change_count() {
        let clipboard = MockClipboard::default();
        let mut bridge = RdClipboardBridge::with_clipboard(clipboard.clone());
        let medium = "x".repeat(ferryx_rd_proto::MAX_CLIPBOARD_TEXT_BYTES + 128);
        clipboard.set_text(&medium).unwrap();
        // Legacy 4 KiB peer reports Oversized once, then Unchanged on repeat poll.
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Oversized
        );
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );

        // Chunked peer accepts up to 2 MiB.
        bridge.set_chunked_text_supported(true);
        clipboard.set_text(&medium).unwrap();
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Send(medium.clone())
        );

        // Oversized snapshot (> 2 MiB) reports Oversized once and advances change_count.
        {
            let mut state = clipboard.state.lock().unwrap();
            state.0.change_count += 1;
            state.0.text = None;
            state.0.oversized = true;
        }
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Oversized
        );
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
    }

    #[derive(Clone, Default)]
    struct MockImageBackend {
        state: Arc<Mutex<(u64, Option<Vec<u8>>)>>,
    }

    impl PlatformClipboardImage for MockImageBackend {
        fn change_count(&self) -> Option<u64> {
            Some(self.state.lock().unwrap().0)
        }

        fn read_png(&self) -> Option<Vec<u8>> {
            self.state.lock().unwrap().1.clone()
        }

        fn write_png(&self, png: &[u8]) -> Result<Option<u64>, String> {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            state.1 = Some(png.to_vec());
            Ok(Some(state.0))
        }
    }

    #[test]
    fn clipboard_image_sync_suppresses_remote_echo_and_sends_new_local_png() {
        let text_backend = MockClipboard::default();
        let image_backend = MockImageBackend::default();
        let mut bridge = RdClipboardBridge::with_backends(text_backend, image_backend.clone());
        let mut png = ferryx_rd_proto::PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[1, 2, 3, 4]);
        bridge.apply_remote_image(&png, true).unwrap();
        assert_eq!(bridge.poll_local_image(true), None);

        let mut local_png = ferryx_rd_proto::PNG_SIGNATURE.to_vec();
        local_png.extend_from_slice(&[9, 8, 7, 6]);
        {
            let mut state = image_backend.state.lock().unwrap();
            state.0 += 1;
            state.1 = Some(local_png.clone());
        }
        assert_eq!(bridge.poll_local_image(true), Some(local_png));
        assert_eq!(bridge.poll_local_image(true), None);
    }

    #[test]
    fn paste_flush_sends_pre_connect_clipboard_once_without_idle_poll_overwrite() {
        let clipboard = MockClipboard::default();
        clipboard.set_text("copied before connect").unwrap();
        let mut bridge = RdClipboardBridge::with_clipboard(clipboard);

        // Idle background polling must not overwrite remote clipboard on connect.
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
        // Explicit paste flushes the pre-connect clipboard exactly once.
        assert_eq!(
            bridge.poll_local_text_for_paste(true),
            ClipboardDecision::Send("copied before connect".into())
        );
        assert_eq!(
            bridge.poll_local_text_for_paste(true),
            ClipboardDecision::Unchanged
        );
    }
}
