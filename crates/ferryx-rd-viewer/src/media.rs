//! Viewer-side audio, cursor framing and synchronous clipboard adapters.
//!
//! Clipboard calls perform OS I/O (bounded subprocesses on Linux). Call them
//! from a std worker thread or a blocking task, never a Tokio reactor thread.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_rd_app::{
    ClipboardDecision, ClipboardError, ClipboardSnapshot, ClipboardSynchronizer, PlatformClipboard,
};
use ferryx_rd_render::{
    AudioError, AudioOutputStatus, AudioQueue, CpalAudioInput, CpalAudioOutput,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::mic::StallWatch;

/// An output that asks for no audio for this long is lost, whatever its stream reported: some
/// audio servers go away without any error. A playing device asks every few ms, also for silence.
const OUTPUT_STALL: Duration = Duration::from_secs(1);
/// Wait after the first attempt that brought no sound; doubles with each further one.
const FIRST_RETRY: Duration = Duration::from_millis(500);
/// Longest wait between attempts, kept for as long as the session lives.
const SLOW_RETRY: Duration = Duration::from_secs(60);
/// Attempts before the wait has grown to [`SLOW_RETRY`]. Later ones are not logged.
const QUICK_ATTEMPTS: u32 = 8;
/// Playing for this long makes the next loss a new incident.
const HEALTHY: Duration = Duration::from_secs(10);

/// Opens the audio output that plays a queue. The returned output plays until it is dropped.
pub trait SpeakerSource: Send + Sync + 'static {
    fn open(
        &self,
        device: Option<&str>,
        queue: AudioQueue,
    ) -> Result<Box<dyn SpeakerOutput>, AudioError>;
}

pub trait SpeakerOutput: Send {
    fn status(&self) -> Result<AudioOutputStatus, AudioError>;
}

/// The OS output through CPAL.
struct CpalSpeakerSource;

impl SpeakerSource for CpalSpeakerSource {
    fn open(
        &self,
        device: Option<&str>,
        queue: AudioQueue,
    ) -> Result<Box<dyn SpeakerOutput>, AudioError> {
        let selected = match device {
            None => None,
            Some(name) => Some(
                CpalAudioOutput::output_devices()?
                    .into_iter()
                    .find(|candidate| candidate.name().ok().as_deref() == Some(name))
                    .ok_or_else(|| {
                        AudioError::Device(format!("Audio output device not found: {name}"))
                    })?,
            ),
        };
        Ok(Box::new(CpalAudioOutput::start_on_device(
            queue,
            selected.as_ref(),
        )?))
    }
}

impl SpeakerOutput for CpalAudioOutput {
    fn status(&self) -> Result<AudioOutputStatus, AudioError> {
        CpalAudioOutput::status(self)
    }
}

/// An open output and the watch on it.
struct Playing {
    output: Box<dyn SpeakerOutput>,
    watch: StallWatch,
    /// Start of the current unbroken run of device callbacks.
    since: Option<Instant>,
    lost: bool,
}

impl Playing {
    fn new(output: Box<dyn SpeakerOutput>, now: Instant) -> Self {
        Self {
            output,
            watch: StallWatch::new(now),
            since: None,
            lost: false,
        }
    }

    fn poll(&mut self, now: Instant) {
        let Ok(status) = self.output.status() else {
            return;
        };
        self.lost = status.disconnected;
        match self.watch.poll(status.callback_count, now) {
            None => {
                self.since.get_or_insert(now);
            }
            Some(quiet) if quiet >= OUTPUT_STALL => {
                self.since = None;
                self.lost = true;
            }
            Some(_) => {}
        }
    }
}

/// `None` when the sound was turned off before the device was touched.
type Opened = Option<Result<Box<dyn SpeakerOutput>, AudioError>>;

/// The viewer's host sound.
///
/// Outputs are opened and closed on threads of their own: the OS can hold either up for seconds
/// while its audio service restarts, and the callers are the session's receive loop and the UI.
/// An output that is lost is reopened until it plays again, on the selected device or, with none
/// selected, on whatever is the default by then.
pub struct RdAudioPlayer {
    queue: AudioQueue,
    source: Arc<dyn SpeakerSource>,
    /// The host sent sound, so an output is wanted unless the user has it off.
    started: bool,
    output: Option<Playing>,
    opening: Option<Receiver<Opened>>,
    /// False while the sound is off or the session over: an attempt that has not reached its
    /// device yet leaves it alone.
    may_open: Arc<AtomicBool>,
    /// Attempts since the sound last played steadily.
    attempts: u32,
    retry_at: Option<Instant>,
    /// Threads closing outputs the player let go of.
    closing: Vec<JoinHandle<()>>,
    device_name: Option<String>,
    /// No output could be opened in this session so far.
    unavailable: bool,
    has_played: bool,
    /// A lost output is being replaced.
    recovering: bool,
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
        Self::with_source(Arc::new(CpalSpeakerSource))
    }
}

impl RdAudioPlayer {
    pub fn with_source(source: Arc<dyn SpeakerSource>) -> Self {
        Self {
            queue: AudioQueue::default(),
            source,
            started: false,
            output: None,
            opening: None,
            may_open: Arc::new(AtomicBool::new(true)),
            attempts: 0,
            retry_at: None,
            closing: Vec::new(),
            device_name: None,
            unavailable: false,
            has_played: false,
            recovering: false,
            muted: false,
            volume: 1.0,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new_headless_for_test() -> Self {
        struct NoSpeaker;
        impl SpeakerSource for NoSpeaker {
            fn open(
                &self,
                _device: Option<&str>,
                _queue: AudioQueue,
            ) -> Result<Box<dyn SpeakerOutput>, AudioError> {
                Err(AudioError::NoOutputDevice)
            }
        }
        let mut player = Self::with_source(Arc::new(NoSpeaker));
        player.unavailable = true;
        player
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn queued_samples(&self) -> usize {
        self.queue
            .queued_samples()
            .expect("audio queue sample count")
    }

    /// Queues decoded stereo PCM. The first one has [`Self::poll`] open the output.
    pub fn push_pcm(&mut self, pcm_f32_le: &[u8]) {
        self.started = true;
        if let Err(err) = self.queue.push_pcm_bytes(pcm_f32_le) {
            tracing::warn!(%err, "remote desktop rejected invalid PCM");
        }
    }

    /// Selects the output device by name; `None` follows the system default. Fails, keeping the
    /// current output, when the device cannot be opened. With the sound off it only remembers the
    /// choice. Blocks for as long as the device takes to open, without holding the player's lock.
    pub fn set_output_device(
        player: &Mutex<Self>,
        device_name: Option<String>,
    ) -> Result<(), AudioError> {
        let device_name = device_name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        let (source, queue, may_open) = {
            let player = player.lock();
            (
                Arc::clone(&player.source),
                player.queue.clone(),
                player.may_open.load(Ordering::SeqCst),
            )
        };
        let opened = if may_open {
            Some(source.open(device_name.as_deref(), queue)?)
        } else {
            None
        };
        let mut player = player.lock();
        player.retire();
        player.device_name = device_name;
        player.unavailable = false;
        player.reset_retry();
        if let Some(output) = opened {
            player.started = true;
            player.install(output, Instant::now());
        }
        Ok(())
    }

    /// Collects a finished open, watches that the output keeps playing, and opens it when it is
    /// missing or lost. Never blocks.
    pub fn poll(&mut self, now: Instant) {
        if let Some(opening) = &self.opening {
            let opened = match opening.try_recv() {
                Ok(opened) => opened,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Some(Err(AudioError::Device(
                    "the output's open thread panicked".to_owned(),
                ))),
            };
            self.opening = None;
            self.apply_open(opened, now);
        }
        if let Some(playing) = &mut self.output {
            playing.poll(now);
            if let Some(since) = playing.since {
                if std::mem::take(&mut self.recovering) {
                    tracing::info!("remote desktop sound is back");
                }
                if now.saturating_duration_since(since) >= HEALTHY {
                    self.reset_retry();
                }
            }
        }
        let wanted = self.started && !self.off();
        let missing = self.output.as_ref().is_none_or(|playing| playing.lost);
        if wanted && missing && self.retry_at.is_none_or(|at| now >= at) {
            self.start_open(now);
        }
    }

    /// The user has the sound off.
    fn off(&self) -> bool {
        self.muted || self.volume == 0.0
    }

    fn reset_retry(&mut self) {
        self.attempts = 0;
        self.retry_at = None;
    }

    /// Opens an output on a thread of its own, after closing the lost one there: that hands the
    /// echo canceller's reference on to the new stream, and keeps attempts from piling up behind
    /// an audio service that does not answer.
    fn start_open(&mut self, now: Instant) {
        self.attempts = self.attempts.saturating_add(1);
        let lost = self.output.take();
        if lost.is_some() {
            self.recovering = true;
            if self.attempts <= QUICK_ATTEMPTS {
                tracing::warn!(
                    attempt = self.attempts,
                    "remote desktop sound stopped; reopening its output"
                );
            }
        }
        let source = Arc::clone(&self.source);
        let queue = self.queue.clone();
        let device = self.device_name.clone();
        let may_open = Arc::clone(&self.may_open);
        let (done, opening) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("ferryx-rd-audio-open".to_owned())
            .spawn(move || {
                drop(lost);
                let opened = may_open
                    .load(Ordering::SeqCst)
                    .then(|| source.open(device.as_deref(), queue));
                // The player may be gone; an output nobody receives is closed here.
                let _ = done.send(opened);
            });
        match spawned {
            Ok(_) => self.opening = Some(opening),
            Err(error) => self.apply_open(Some(Err(AudioError::Device(error.to_string()))), now),
        }
    }

    fn apply_open(&mut self, opened: Opened, now: Instant) {
        let doublings = self.attempts.clamp(1, QUICK_ATTEMPTS) - 1;
        self.retry_at = Some(now + (FIRST_RETRY * 2_u32.pow(doublings)).min(SLOW_RETRY));
        match opened {
            Some(Ok(output)) => {
                self.unavailable = false;
                self.install(output, now);
            }
            Some(Err(err)) => {
                // Once an output has played, the sound stays with it: the WebView would play it
                // on another device, unheard by the echo canceller.
                self.unavailable |= !self.has_played;
                if self.attempts <= QUICK_ATTEMPTS {
                    tracing::warn!(%err, "remote desktop audio output unavailable; continuing without audio");
                }
                if self.attempts == QUICK_ATTEMPTS {
                    tracing::warn!("no remote desktop sound yet; from now on trying once a minute");
                }
            }
            None => self.reset_retry(),
        }
    }

    fn install(&mut self, output: Box<dyn SpeakerOutput>, now: Instant) {
        self.has_played = true;
        self.output = Some(Playing::new(output, now));
        if !self.may_open.load(Ordering::SeqCst) {
            self.retire();
            self.reset_retry();
        }
        // What piled up while the device opened would stay as extra delay.
        let _ = self.queue.clear();
    }

    /// Lets go of the output and of any open in flight. Closing them can take a while.
    fn retire(&mut self) {
        let retired = (self.opening.take(), self.output.take());
        if retired.0.is_none() && retired.1.is_none() {
            return;
        }
        self.closing.retain(|closer| !closer.is_finished());
        let closed = std::thread::Builder::new()
            .name("ferryx-rd-audio-close".to_owned())
            .spawn(move || drop(retired));
        match closed {
            Ok(closer) => self.closing.push(closer),
            Err(error) => {
                tracing::warn!(%error, "remote desktop audio closed on the caller's thread");
            }
        }
    }

    /// Whether this player, rather than the WebView, plays the host's sound: always, unless no
    /// output could be opened in this session.
    pub fn owns_playback(&self) -> bool {
        !self.unavailable
    }

    /// How long a sample pushed now waits before the listener hears it: the
    /// queued audio plus the output device's own latency. `None` until a
    /// device is playing.
    pub fn buffered_latency(&self) -> Option<Duration> {
        let status = self.output.as_ref()?.output.status().ok()?;
        let frames =
            self.queue.queued_samples().ok()? as u64 / u64::from(ferryx_rd_render::AUDIO_CHANNELS);
        let queued_us = frames * 1_000_000 / u64::from(ferryx_rd_render::AUDIO_SAMPLE_RATE);
        Some(Duration::from_micros(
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
        let was_off = self.off();
        self.volume = clamped;
        self.muted = muted;
        if was_off && !self.off() {
            // Turning the sound on is worth an attempt at once.
            self.reset_retry();
        }
        self.may_open.store(!self.off(), Ordering::SeqCst);
    }

    pub fn stats(&self) -> (bool, u64, u64) {
        (
            self.output.is_some(),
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

    /// Ends the session's sound. Never waits for the audio service.
    pub fn stop(&mut self) {
        self.started = false;
        self.may_open.store(false, Ordering::SeqCst);
        let _ = self.queue.clear();
        self.retire();
    }

    /// Waits for an open in flight and for every close, so tests observe their results without
    /// polling.
    #[cfg(any(test, feature = "test-support"))]
    pub fn settle(&mut self, now: Instant) {
        if let Some(opening) = self.opening.take() {
            let opened = opening
                .recv_timeout(Duration::from_secs(10))
                .expect("the output open did not finish");
            self.apply_open(opened, now);
        }
        for closer in self.closing.drain(..) {
            closer.join().expect("the output close panicked");
        }
    }
}

impl Drop for RdAudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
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

/// Maximum number of cursor shapes retained in the viewer-side LRU cache.
/// Kept in sync with the frontend `RemoteDesktopPane` cursor LRU cache capacity.
pub const CURSOR_SHAPE_LRU_CAPACITY: usize = 64;

#[derive(Default)]
pub struct RdCursorEncoder {
    /// Most-recently-used cursor shape IDs already delivered to the frontend
    /// (oldest at index 0, newest at the back). Bounded by [`CURSOR_SHAPE_LRU_CAPACITY`].
    sent_shape_ids: Vec<u32>,
}

impl RdCursorEncoder {
    /// Clears the delivered cursor shape cache (e.g. across reconnects where a new host
    /// session may reuse the same numeric shape IDs for different bitmaps).
    pub fn reset(&mut self) {
        self.sent_shape_ids.clear();
    }

    /// Number of cursor shapes currently tracked in the LRU cache.
    pub fn cached_len(&self) -> usize {
        self.sent_shape_ids.len()
    }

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
        if let Some(id) = shape_id {
            if let Some(pos) = self.sent_shape_ids.iter().rposition(|&cached| cached == id) {
                // Promote hit to MRU (back) without re-encoding or resending RGBA bytes.
                if pos + 1 < self.sent_shape_ids.len() {
                    self.sent_shape_ids[pos..].rotate_left(1);
                }
            } else if let Some(shape) = shape_lookup(id) {
                payload.rgba_base64 = Some(STANDARD.encode(&shape.rgba));
                payload.width = Some(shape.width);
                payload.height = Some(shape.height);
                payload.hotspot_x = Some(shape.hotspot_x);
                payload.hotspot_y = Some(shape.hotspot_y);
                if self.sent_shape_ids.len() >= CURSOR_SHAPE_LRU_CAPACITY {
                    self.sent_shape_ids.remove(0);
                }
                self.sent_shape_ids.push(id);
            }
            // Do not mark a cache miss sent: a later update must retry it.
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
        let initial_count = match clipboard.change_count() {
            Some(count) => count,
            None => match clipboard.snapshot() {
                Ok(snapshot) => snapshot.change_count,
                Err(err) => {
                    tracing::debug!(%err, "remote desktop clipboard initially unavailable");
                    0
                }
            },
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
        let count = change_count
            .or_else(|| self.clipboard.change_count())
            .or_else(|| self.clipboard.snapshot().ok().map(|s| s.change_count));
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
        if let Some(change_count) = self.clipboard.change_count() {
            if let Some(decision) = self.synchronizer.check_change_count(change_count) {
                return decision;
            }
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
            .any(|kind| ferryx_rd_app::is_non_syncable_clipboard_type(kind))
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

/// Ensures an arbitrary supported image payload (PNG/JPEG/WebP/GIF) is encoded as PNG bytes.
pub fn ensure_png_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.is_empty() {
        return Err("Clipboard image is empty".to_owned());
    }
    if bytes.starts_with(ferryx_rd_proto::PNG_SIGNATURE) {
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

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardContentsOptions,
        NSPasteboardTypePNG, NSPasteboardTypeString,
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

    fn pasteboard_is_non_syncable(pasteboard: &NSPasteboard) -> bool {
        pasteboard.types().is_some_and(|types| {
            types.iter().any(|ty| {
                let ty = ty.to_string();
                ferryx_rd_app::is_non_syncable_clipboard_type(&ty)
            })
        })
    }

    impl PlatformClipboard for Clipboard {
        fn change_count(&self) -> Option<u64> {
            objc2::rc::autoreleasepool(|_| {
                Some(NSPasteboard::generalPasteboard().changeCount() as u64)
            })
        }

        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            objc2::rc::autoreleasepool(|_| {
                let pasteboard = NSPasteboard::generalPasteboard();
                let change_count = pasteboard.changeCount() as u64;
                let types: Vec<String> = pasteboard
                    .types()
                    .map(|types| types.iter().map(|ty| ty.to_string()).collect())
                    .unwrap_or_default();
                if types
                    .iter()
                    .any(|ty| ferryx_rd_app::is_non_syncable_clipboard_type(ty))
                {
                    return Ok(ClipboardSnapshot {
                        change_count,
                        text: None,
                        types,
                        oversized: false,
                    });
                }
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
                // Keep RD-synced writes local to this Mac so macOS Universal Clipboard
                // does not re-broadcast them back to the peer.
                pasteboard
                    .prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
                unsafe {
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
                if pasteboard_is_non_syncable(&pasteboard) {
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
                pasteboard
                    .prepareForNewContentsWithOptions(NSPasteboardContentsOptions::CurrentHostOnly);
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
                CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
                GetClipboardFormatNameW, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
                OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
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
        fn change_count(&self) -> Option<u64> {
            Some(unsafe { GetClipboardSequenceNumber() } as u64)
        }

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
            let bytes = read_windows_clipboard_image_bytes()?;
            let png = ensure_png_bytes(&bytes).ok()?;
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

    fn sniff_image_bytes(bytes: &[u8]) -> bool {
        bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47])
            || bytes.starts_with(&[0xFF, 0xD8, 0xFF])
            || bytes.starts_with(b"GIF8")
            || (bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP")
    }

    fn is_passthrough_image_path(path: &std::path::Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "jpg" | "jpeg" | "gif" | "webp"
                )
            })
    }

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

    fn first_dropped_path(drop: &[u8]) -> Option<std::path::PathBuf> {
        let offset = read_u32(drop, 0)? as usize;
        let wide = read_u32(drop, 16)? != 0;
        let list = drop.get(offset..)?;
        let path = if wide {
            let units: Vec<u16> = list
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            String::from_utf16(&units).ok()?
        } else {
            let bytes: Vec<u8> = list.iter().copied().take_while(|byte| *byte != 0).collect();
            String::from_utf8(bytes).ok()?
        };
        (!path.is_empty()).then(|| std::path::PathBuf::from(path))
    }

    fn dib_to_png(dib: &[u8]) -> Option<Vec<u8>> {
        const BITMAP_INFO_HEADER_BYTES: usize = 40;
        const BI_RGB: u32 = 0;
        const BI_BITFIELDS: u32 = 3;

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
        if compression != BI_RGB && !(compression == BI_BITFIELDS && bit_count == 32) {
            return None;
        }
        let top_down = raw_height < 0;
        let height = raw_height.unsigned_abs() as usize;
        let width = width as usize;

        let mut pixel_offset = header_bytes;
        if compression == BI_BITFIELDS && header_bytes == BITMAP_INFO_HEADER_BYTES {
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
        if channels == 4 && !any_alpha {
            for pixel in rgba.chunks_exact_mut(4) {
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

    fn read_windows_clipboard_image_bytes() -> Option<Vec<u8>> {
        const CF_DIB_ID: u32 = 8;
        const CF_HDROP_ID: u32 = 15;
        const CF_DIBV5_ID: u32 = 17;

        let _guard = OpenGuard::open_for_read().ok()?;
        let read_format = |format: u32| -> Option<Vec<u8>> {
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
            let length =
                unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
            if length > 0 {
                let label = String::from_utf16_lossy(&name[..length as usize]).to_ascii_lowercase();
                if matches!(
                    label.as_str(),
                    "png"
                        | "image/png"
                        | "jfif"
                        | "image/jpeg"
                        | "gif"
                        | "image/gif"
                        | "image/webp"
                ) {
                    encoded_formats.push(format);
                }
            }
        }

        for format in encoded_formats {
            if let Some(bytes) = read_format(format) {
                if !bytes.is_empty() && sniff_image_bytes(&bytes) {
                    return Some(bytes);
                }
            }
        }
        if let Some(png) = dib_format
            .and_then(read_format)
            .and_then(|dib| dib_to_png(&dib))
        {
            if !png.is_empty() {
                return Some(png);
            }
        }
        let path = hdrop_format
            .and_then(read_format)
            .and_then(|drop| first_dropped_path(&drop))?;
        if !is_passthrough_image_path(&path) {
            return None;
        }
        let bytes = std::fs::read(&path).ok()?;
        (!bytes.is_empty()).then_some(bytes)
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

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::mpsc::SyncSender;
    use std::sync::{Arc, Mutex};

    use ferryx_rd_render::AudioRenderer;

    #[derive(Default)]
    struct FakeSpeakerState {
        /// The newest stream's renderer and callback count, tagged with its open number.
        stream: Mutex<Option<(usize, AudioRenderer, Arc<FakeStream>)>>,
        opens: AtomicUsize,
        /// Every open (with its device) and close, in order.
        log: Mutex<Vec<String>>,
        service_down: AtomicBool,
        /// Set by `hold_next_open`: (open reached the device, release the open).
        hold: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
        /// Set by `watch_opens`.
        opened: Mutex<Option<mpsc::Sender<usize>>>,
        /// Set by `watch_closes`.
        closed: Mutex<Option<mpsc::Sender<usize>>>,
    }

    #[derive(Default)]
    struct FakeStream {
        callbacks: AtomicU64,
        disconnected: AtomicBool,
    }

    /// An output device whose callbacks the test makes.
    #[derive(Default, Clone)]
    pub struct FakeSpeaker(Arc<FakeSpeakerState>);

    struct FakeOutput(Arc<FakeSpeakerState>, usize, Arc<FakeStream>);

    impl Drop for FakeOutput {
        fn drop(&mut self) {
            let own = self.1;
            self.0
                .stream
                .lock()
                .unwrap()
                .take_if(|(open, ..)| *open == own);
            self.0.log.lock().unwrap().push(format!("close {own}"));
            if let Some(closed) = self.0.closed.lock().unwrap().as_ref() {
                // The test may have stopped listening.
                closed.send(own).ok();
            }
        }
    }

    impl SpeakerOutput for FakeOutput {
        fn status(&self) -> Result<AudioOutputStatus, AudioError> {
            Ok(AudioOutputStatus {
                callback_count: self.2.callbacks.load(Ordering::SeqCst),
                disconnected: self.2.disconnected.load(Ordering::SeqCst),
                ..AudioOutputStatus::default()
            })
        }
    }

    impl SpeakerSource for FakeSpeaker {
        fn open(
            &self,
            device: Option<&str>,
            queue: AudioQueue,
        ) -> Result<Box<dyn SpeakerOutput>, AudioError> {
            let open = self.0.opens.fetch_add(1, Ordering::SeqCst) + 1;
            self.0
                .log
                .lock()
                .unwrap()
                .push(format!("open {open} {}", device.unwrap_or("default")));
            if let Some(opened) = self.0.opened.lock().unwrap().as_ref() {
                // The test may have stopped listening.
                opened.send(open).ok();
            }
            let hold = self.0.hold.lock().unwrap().take();
            if let Some((reached, release)) = hold {
                // Like an audio service that does not answer.
                reached.send(()).expect("the test waits for the open");
                release.recv().expect("the test releases the open");
            }
            if self.0.service_down.load(Ordering::SeqCst) {
                return Err(AudioError::NoOutputDevice);
            }
            let stream = Arc::new(FakeStream::default());
            *self.0.stream.lock().unwrap() = Some((
                open,
                AudioRenderer::new(queue, 48_000, 2),
                Arc::clone(&stream),
            ));
            Ok(Box::new(FakeOutput(Arc::clone(&self.0), open, stream)))
        }
    }

    impl FakeSpeaker {
        /// Reports the number of every open from now on.
        pub fn watch_opens(&self) -> Receiver<usize> {
            let (opened, opens) = mpsc::channel();
            *self.0.opened.lock().unwrap() = Some(opened);
            opens
        }

        /// Reports the number of every output that closes from now on.
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn watch_closes(&self) -> Receiver<usize> {
            let (closed, closes) = mpsc::channel();
            *self.0.closed.lock().unwrap() = Some(closed);
            closes
        }

        /// Makes the next open report that it reached the device and then wait for its release.
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn hold_next_open(&self) -> (Receiver<()>, SyncSender<()>) {
            let (reached_tx, reached) = mpsc::sync_channel(1);
            let (release, release_rx) = mpsc::sync_channel(1);
            *self.0.hold.lock().unwrap() = Some((reached_tx, release_rx));
            (reached, release)
        }

        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn opens(&self) -> usize {
            self.0.opens.load(Ordering::SeqCst)
        }

        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn log(&self) -> Vec<String> {
            self.0.log.lock().unwrap().clone()
        }

        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn set_service_down(&self, down: bool) {
            self.0.service_down.store(down, Ordering::SeqCst);
        }

        /// One 10 ms device callback; what it played, or `None` when no stream is open.
        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn callback(&self) -> Option<[f32; 960]> {
            let mut stream = self.0.stream.lock().unwrap();
            let (_, renderer, state) = stream.as_mut()?;
            let mut played = [0.0; 960];
            renderer.render(&mut played);
            state.callbacks.fetch_add(1, Ordering::SeqCst);
            Some(played)
        }

        #[cfg_attr(not(test), allow(dead_code))]
        pub(crate) fn disconnect(&self) {
            let stream = self.0.stream.lock().unwrap();
            let (_, _, state) = stream.as_ref().expect("stream open");
            state.disconnected.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::test_support::*;
    use super::*;
    use std::sync::{Arc, Mutex};

    use ferryx_rd_render::{VoiceProcessor, MIC_FRAME_SAMPLES};

    const POLL: Duration = Duration::from_millis(20);

    /// Polls like the session loop from `from` to `to`, running `step` before every poll.
    fn watch(
        player: &mut RdAudioPlayer,
        from: Instant,
        to: Instant,
        mut step: impl FnMut(),
    ) -> Instant {
        let mut now = from;
        while now < to {
            now = (now + POLL).min(to);
            step();
            player.poll(now);
            player.settle(now);
        }
        now
    }

    fn ten_ms() -> Vec<u8> {
        pcm(&[0.25; 960])
    }

    /// The host sent sound and the output plays.
    fn playing() -> (RdAudioPlayer, FakeSpeaker, Instant) {
        let speaker = FakeSpeaker::default();
        let mut player = RdAudioPlayer::with_source(Arc::new(speaker.clone()));
        let start = Instant::now();
        player.push_pcm(&ten_ms());
        player.poll(start);
        player.settle(start);
        assert_eq!(speaker.opens(), 1);
        let now = watch(&mut player, start, start + HEALTHY + POLL * 2, || {
            speaker.callback().expect("stream open");
        });
        (player, speaker, now)
    }

    fn pcm(samples: &[f32]) -> Vec<u8> {
        samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    fn headless_player() -> RdAudioPlayer {
        RdAudioPlayer::new_headless_for_test()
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
    fn a_silent_service_restart_reopens_the_output_with_current_sound() {
        let (mut player, speaker, stopped) = playing();
        // No callback and no error from here on, while the host's sound keeps coming.
        let almost = stopped + OUTPUT_STALL - Duration::from_millis(1);
        watch(&mut player, stopped, almost, || {});
        assert_eq!(speaker.opens(), 1);
        for _ in 0..20 {
            player.push_pcm(&ten_ms());
        }
        let back = watch(&mut player, almost, stopped + OUTPUT_STALL, || {});
        assert_eq!(speaker.opens(), 2);
        assert_eq!(player.queued_samples(), 0, "no backlog adds to the delay");

        player.push_pcm(&ten_ms());
        assert_eq!(speaker.callback().expect("stream open"), [0.25; 960]);
        watch(&mut player, back, back + HEALTHY * 2, || {
            speaker.callback().expect("stream open");
        });
        assert_eq!(speaker.opens(), 2);
    }

    #[test]
    fn a_silent_host_does_not_look_like_a_dead_output() {
        // Not one more packet arrives after the first; the device goes on asking.
        let (mut player, speaker, now) = playing();
        watch(&mut player, now, now + Duration::from_secs(120), || {
            assert_eq!(speaker.callback().expect("stream open"), [0.0; 960]);
        });
        assert_eq!(speaker.opens(), 1);
    }

    #[test]
    fn a_lost_device_is_reopened_without_waiting_for_a_stall() {
        let (mut player, speaker, now) = playing();
        speaker.disconnect();
        watch(&mut player, now, now + POLL, || {});
        assert_eq!(speaker.opens(), 2);
    }

    #[test]
    fn attempts_go_on_with_growing_waits_up_to_a_minute() {
        let (mut player, speaker, stopped) = playing();
        speaker.set_service_down(true);
        let mut now = stopped;
        let mut attempts = Vec::new();
        while now < stopped + Duration::from_secs(600) {
            let before = speaker.opens();
            now = watch(&mut player, now, now + POLL, || {});
            if speaker.opens() > before {
                attempts.push(now);
            }
        }
        assert_eq!(attempts[0], stopped + OUTPUT_STALL);
        let waits: Vec<_> = attempts.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(
            waits[..7],
            [500, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000].map(Duration::from_millis)
        );
        assert!(waits.len() > 12, "{waits:?}");
        assert!(waits[7..].iter().all(|wait| *wait == SLOW_RETRY));

        speaker.set_service_down(false);
        now = watch(&mut player, now, now + SLOW_RETRY, || {
            speaker.callback();
        });
        assert!(speaker.callback().is_some(), "the sound is back");
        // Steady sound ends the incident: the next loss is answered at once again.
        now = watch(&mut player, now, now + HEALTHY + POLL * 2, || {
            speaker.callback();
        });
        let before = speaker.opens();
        watch(&mut player, now, now + OUTPUT_STALL, || {});
        assert_eq!(speaker.opens(), before + 1);
    }

    #[test]
    fn a_reopen_uses_the_selected_device_and_else_the_default() {
        let (player, speaker, stopped) = playing();
        let player = parking_lot::Mutex::new(player);
        let lose = |now: Instant| {
            let mut player = player.lock();
            watch(&mut player, now, now + OUTPUT_STALL + POLL * 2, || {})
        };
        let now = lose(stopped);
        RdAudioPlayer::set_output_device(&player, Some(" Headset ".into())).unwrap();
        player.lock().settle(now);
        lose(now);
        let mut opens = speaker.log();
        opens.retain(|line| line.starts_with("open"));
        assert_eq!(
            opens,
            [
                "open 1 default",
                "open 2 default",
                "open 3 Headset",
                "open 4 Headset"
            ]
        );
    }

    #[test]
    fn no_device_is_opened_while_the_sound_is_off() {
        for (muted, volume) in [(true, 1.0), (false, 0.0)] {
            let speaker = FakeSpeaker::default();
            let mut player = RdAudioPlayer::with_source(Arc::new(speaker.clone()));
            player.set_audio(muted, volume);
            player.push_pcm(&ten_ms());
            let mut now = watch(
                &mut player,
                Instant::now(),
                Instant::now() + Duration::from_secs(5),
                || {},
            );
            let player = parking_lot::Mutex::new(player);
            RdAudioPlayer::set_output_device(&player, Some("Headset".into())).unwrap();
            let mut player = player.into_inner();
            assert_eq!(speaker.opens(), 0);

            player.set_audio(false, 1.0);
            now = watch(&mut player, now, now + POLL, || {});
            assert_eq!(speaker.log(), ["open 1 Headset"]);

            // Lost while off: left alone until the sound is wanted again.
            player.set_audio(muted, volume);
            now = watch(&mut player, now, now + Duration::from_secs(90), || {});
            assert_eq!(speaker.opens(), 1);
            player.set_audio(false, 1.0);
            watch(&mut player, now, now + POLL, || {});
            assert_eq!(speaker.opens(), 2);
        }
    }

    #[test]
    fn an_audio_service_that_does_not_answer_holds_nobody_up() {
        let (mut player, speaker, stopped) = playing();
        let (reached, release) = speaker.hold_next_open();
        let mut now = stopped;
        while now < stopped + OUTPUT_STALL {
            now += POLL;
            player.poll(now);
        }
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("the reopen reached the device");
        // The receive loop goes on, and no second attempt piles up behind the first.
        while now < stopped + SLOW_RETRY {
            now += POLL;
            player.push_pcm(&ten_ms());
            player.poll(now);
        }
        assert_eq!(speaker.opens(), 2);
        assert!(player.owns_playback(), "the WebView does not take over");

        // The session ends while the open still hangs; what it opens late is closed again.
        let closes = speaker.watch_closes();
        player.stop();
        player.settle(now);
        release.send(()).expect("the open waits for its release");
        let closed = closes
            .recv_timeout(Duration::from_secs(10))
            .expect("the late output is closed");
        assert_eq!(closed, 2);
    }

    #[test]
    fn choosing_a_device_does_not_lock_the_player_while_it_opens() {
        let (player, speaker, _) = playing();
        let player = Arc::new(parking_lot::Mutex::new(player));
        let (reached, release) = speaker.hold_next_open();
        let choosing = std::thread::spawn({
            let player = Arc::clone(&player);
            move || RdAudioPlayer::set_output_device(&player, Some("Headset".into()))
        });
        reached
            .recv_timeout(Duration::from_secs(10))
            .expect("the device is opening");
        assert!(player.try_lock().is_some(), "the receive loop can go on");
        release.send(()).expect("the open waits for its release");
        choosing.join().unwrap().unwrap();

        speaker.set_service_down(true);
        assert!(RdAudioPlayer::set_output_device(&player, Some("Gone".into())).is_err());
        assert_eq!(player.lock().device_name.as_deref(), Some("Headset"));
        assert!(player.lock().stats().0, "the current output stays");
    }

    #[test]
    fn the_echo_reference_moves_to_the_reopened_output() {
        let (mut player, speaker, now) = playing();
        let mut voice = VoiceProcessor::new(&player.playback_queue()).unwrap();
        let mut hear = |frames: usize| {
            for _ in 0..frames {
                speaker.callback().expect("stream open");
                voice.process(&mut [0.0; MIC_FRAME_SAMPLES]).unwrap();
            }
            voice.stats()
        };
        let before = hear(50);
        assert_eq!(before.playback_streams, 1);

        player.poll(now);
        watch(&mut player, now, now + OUTPUT_STALL, || {});
        assert_eq!(
            speaker.log(),
            ["open 1 default", "close 1", "open 2 default"],
            "the dead stream lets go of the reference first"
        );
        let after = hear(50);
        assert_eq!(after.playback_streams, 2, "the canceller started over");
        assert_eq!(after.reference_gaps, 0);
        // The first frame after the change only announces the new stream.
        assert!(after.reference_frames >= before.reference_frames + 49);
    }

    #[test]
    fn the_webview_plays_until_an_output_opens_and_never_after() {
        let speaker = FakeSpeaker::default();
        speaker.set_service_down(true);
        let mut player = RdAudioPlayer::with_source(Arc::new(speaker.clone()));
        let start = Instant::now();
        assert!(player.owns_playback(), "nothing has failed yet");
        player.push_pcm(&ten_ms());
        let now = watch(&mut player, start, start + POLL, || {});
        assert_eq!(player.queued_samples(), 960, "a failed open loses no sound");
        assert_eq!(player.stats(), (false, 0, 0));
        assert!(!player.owns_playback());

        speaker.set_service_down(false);
        let now = watch(&mut player, now, now + FIRST_RETRY, || {});
        assert!(player.owns_playback());
        assert!(player.stats().0);

        speaker.set_service_down(true);
        watch(&mut player, now, now + OUTPUT_STALL * 2, || {});
        assert!(!player.stats().0);
        assert!(player.owns_playback());
    }

    #[test]
    fn stop_clears_pcm_and_closes_the_output() {
        let (mut player, speaker, now) = playing();
        player.push_pcm(&ten_ms());
        player.stop();
        player.settle(now);
        assert_eq!(player.queued_samples(), 0);
        assert!(!player.stats().0);
        assert_eq!(speaker.log(), ["open 1 default", "close 1"]);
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

    #[test]
    fn cursor_lru_avoids_thrashing_on_alternating_shapes() {
        let mut encoder = RdCursorEncoder::default();
        let mut lookups = 0usize;
        for step in 0..100 {
            let shape_id = if step % 2 == 0 { 1 } else { 2 };
            let cursor = ferryx_rd_app::CursorState {
                x: 0.5,
                y: 0.5,
                cursor_type: 0,
                shape_id,
            };
            let decoded = decode_cursor(&encoder.encode(&cursor, |id| {
                lookups += 1;
                Some(shape(id, [id as u8, 2, 3, 255]))
            }));
            assert_eq!(decoded["shapeId"], shape_id);
            if step < 2 {
                assert!(decoded.get("rgbaBase64").is_some());
            } else {
                assert!(decoded.get("rgbaBase64").is_none());
            }
        }
        assert_eq!(lookups, 2);
        assert_eq!(encoder.cached_len(), 2);
    }

    #[test]
    fn cursor_lru_evicts_least_recently_used_beyond_capacity_and_resets() {
        let mut encoder = RdCursorEncoder::default();
        let mut lookups = 0usize;
        for id in 1..=(CURSOR_SHAPE_LRU_CAPACITY as u32) {
            let cursor = ferryx_rd_app::CursorState {
                x: 0.1,
                y: 0.2,
                cursor_type: 0,
                shape_id: id,
            };
            let decoded = decode_cursor(&encoder.encode(&cursor, |sid| {
                lookups += 1;
                Some(shape(sid, [sid as u8, 0, 0, 255]))
            }));
            assert!(decoded.get("rgbaBase64").is_some());
        }
        assert_eq!(lookups, CURSOR_SHAPE_LRU_CAPACITY);
        assert_eq!(encoder.cached_len(), CURSOR_SHAPE_LRU_CAPACITY);

        // Touch shape 1 so it becomes MRU and shape 2 becomes LRU.
        let hit = decode_cursor(&encoder.encode(
            &ferryx_rd_app::CursorState {
                x: 0.2,
                y: 0.3,
                cursor_type: 0,
                shape_id: 1,
            },
            |_| panic!("shape 1 should still be cached"),
        ));
        assert!(hit.get("rgbaBase64").is_none());

        // Insert shape 65: must evict LRU (shape 2), NOT shape 1.
        let next_id = (CURSOR_SHAPE_LRU_CAPACITY as u32) + 1;
        let inserted = decode_cursor(&encoder.encode(
            &ferryx_rd_app::CursorState {
                x: 0.3,
                y: 0.4,
                cursor_type: 0,
                shape_id: next_id,
            },
            |sid| {
                lookups += 1;
                Some(shape(sid, [9, 9, 9, 255]))
            },
        ));
        assert!(inserted.get("rgbaBase64").is_some());
        assert_eq!(encoder.cached_len(), CURSOR_SHAPE_LRU_CAPACITY);

        // Shape 1 must still be cached (no lookup).
        let still_cached = decode_cursor(&encoder.encode(
            &ferryx_rd_app::CursorState {
                x: 0.4,
                y: 0.5,
                cursor_type: 0,
                shape_id: 1,
            },
            |_| panic!("shape 1 should survive eviction of shape 2"),
        ));
        assert!(still_cached.get("rgbaBase64").is_none());

        // Shape 2 was evicted and must trigger a fresh lookup + resend.
        let resent = decode_cursor(&encoder.encode(
            &ferryx_rd_app::CursorState {
                x: 0.5,
                y: 0.6,
                cursor_type: 0,
                shape_id: 2,
            },
            |sid| {
                lookups += 1;
                Some(shape(sid, [2, 0, 0, 255]))
            },
        ));
        assert!(resent.get("rgbaBase64").is_some());
        assert_eq!(lookups, CURSOR_SHAPE_LRU_CAPACITY + 2);

        // Reset clears the cache so a reconnected host session re-sends shape 1.
        encoder.reset();
        assert_eq!(encoder.cached_len(), 0);
        let after_reset = decode_cursor(&encoder.encode(
            &ferryx_rd_app::CursorState {
                x: 0.6,
                y: 0.7,
                cursor_type: 0,
                shape_id: 1,
            },
            |sid| {
                lookups += 1;
                Some(shape(sid, [1, 1, 1, 255]))
            },
        ));
        assert!(after_reset.get("rgbaBase64").is_some());
        assert_eq!(lookups, CURSOR_SHAPE_LRU_CAPACITY + 3);
    }

    #[test]
    fn cursor_lru_preserves_cache_across_legacy_zero_shape_and_missing_lookup() {
        let mut encoder = RdCursorEncoder::default();
        let cursor_a = ferryx_rd_app::CursorState {
            x: 0.25,
            y: 0.25,
            cursor_type: 0,
            shape_id: 42,
        };
        let first = decode_cursor(&encoder.encode(&cursor_a, |id| Some(shape(id, [7, 8, 9, 255]))));
        assert!(first.get("rgbaBase64").is_some());

        // Transient legacy cursor (shape_id = 0) and missing shape lookup (99 -> None)
        // must not evict or corrupt previously cached shape 42.
        let _ = encoder.encode(&ferryx_rd_app::CursorState::default(), |_| {
            panic!("zero shape_id must not call lookup")
        });
        let missing = decode_cursor(&encoder.encode(
            &ferryx_rd_app::CursorState {
                x: 0.3,
                y: 0.3,
                cursor_type: 0,
                shape_id: 99,
            },
            |_| None,
        ));
        assert!(missing.get("rgbaBase64").is_none());

        let hit = decode_cursor(&encoder.encode(&cursor_a, |_| {
            panic!("shape 42 must remain cached after legacy and missing updates")
        }));
        assert!(hit.get("rgbaBase64").is_none());
        assert_eq!(encoder.cached_len(), 1);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_cursor_encoder_lru() {
        let rgba_a = vec![0xAAu8; 64 * 64 * 4];
        let rgba_b = vec![0x55u8; 64 * 64 * 4];
        let shape_a = ferryx_rd_proto::CursorShape {
            shape_id: 1,
            width: 64,
            height: 64,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba: rgba_a,
        };
        let shape_b = ferryx_rd_proto::CursorShape {
            shape_id: 2,
            width: 64,
            height: 64,
            hotspot_x: 8,
            hotspot_y: 8,
            rgba: rgba_b,
        };

        let mut encoder = RdCursorEncoder::default();
        let mut total_bytes = 0usize;
        let mut lookups = 0usize;
        let started = Instant::now();
        for step in 0..1_000u32 {
            let shape_id = if step % 2 == 0 { 1 } else { 2 };
            let cursor = ferryx_rd_app::CursorState {
                x: 0.5,
                y: 0.5,
                cursor_type: 0,
                shape_id,
            };
            let frame = encoder.encode(&cursor, |id| {
                lookups += 1;
                Some(if id == 1 {
                    shape_a.clone()
                } else {
                    shape_b.clone()
                })
            });
            total_bytes += frame.len();
        }
        let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(lookups, 2);
        println!(
            "10WH_BENCH rd_cursor_encoder_lru transitions=1000 lookups={} total_bytes={} elapsed_ms={:.3}",
            lookups, total_bytes, elapsed_ms
        );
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

    #[derive(Clone, Default)]
    struct CountingClipboard {
        state: Arc<Mutex<(ClipboardSnapshot, usize)>>,
    }

    impl PlatformClipboard for CountingClipboard {
        fn change_count(&self) -> Option<u64> {
            Some(self.state.lock().unwrap().0.change_count)
        }

        fn snapshot(&self) -> Result<ClipboardSnapshot, ClipboardError> {
            let mut state = self.state.lock().unwrap();
            state.1 += 1;
            Ok(state.0.clone())
        }

        fn set_text(&self, text: &str) -> Result<u64, ClipboardError> {
            let mut state = self.state.lock().unwrap();
            state.0.change_count += 1;
            state.0.text = Some(text.to_owned());
            state.0.types = vec!["public.utf8-plain-text".to_owned()];
            Ok(state.0.change_count)
        }
    }

    #[test]
    fn idle_polls_and_echo_suppression_skip_snapshot_reads_when_change_count_is_available() {
        let clipboard = CountingClipboard::default();
        clipboard.set_text("from before connect").unwrap();
        let mut bridge = RdClipboardBridge::with_clipboard(clipboard.clone());
        assert_eq!(
            clipboard.state.lock().unwrap().1,
            0,
            "bridge construction must not materialize clipboard contents"
        );

        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
        assert_eq!(
            clipboard.state.lock().unwrap().1,
            0,
            "unchanged polls must not read clipboard payload"
        );

        bridge.apply_remote_text("from remote", true);
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::SuppressEcho
        );
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
        assert_eq!(
            clipboard.state.lock().unwrap().1,
            0,
            "echo-suppressed polls must not read clipboard payload"
        );

        // A Universal Clipboard promise bumps changeCount once, is marked Concealed,
        // and subsequent polls never re-read it.
        {
            let mut state = clipboard.state.lock().unwrap();
            state.0.change_count += 1;
            state.0.text = None;
            state.0.types = vec![ferryx_rd_app::UNIVERSAL_CLIPBOARD_TYPE.to_owned()];
        }
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Concealed
        );
        assert_eq!(clipboard.state.lock().unwrap().1, 1);
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
        assert_eq!(clipboard.state.lock().unwrap().1, 1);

        // A real local copy triggers one snapshot read and sends once.
        clipboard.set_text("local copy").unwrap();
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Send("local copy".to_owned())
        );
        assert_eq!(clipboard.state.lock().unwrap().1, 2);
        assert_eq!(
            bridge.poll_local_text_decision(true),
            ClipboardDecision::Unchanged
        );
        assert_eq!(clipboard.state.lock().unwrap().1, 2);
    }
}
