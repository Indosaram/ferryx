//! Viewer microphone uplink: the local microphone, cleaned by WebRTC AEC3 against exactly what this
//! viewer plays, encoded as 10 ms Opus voice and sent to the host as `MicFrame`s.
//!
//! Capture runs only while the host negotiated `MIC_UPLINK`, its latest `MicStatus` grants the
//! microphone with a ready virtual microphone, and the viewer turned the microphone on. Otherwise
//! no input stream is open. The switch is only ever turned on by the viewer: it turns itself off
//! when the host takes the microphone away (link lost, grant revoked, virtual microphone gone) or
//! the OS refuses access, so nothing that happens later turns it back on. A device that is unplugged
//! or stops delivering frames is reopened, and reported as failing until frames arrive again.
//! Frames are cleaned, encoded and sent on the capture worker thread, never on the session's
//! receive loop. The device is opened on its own short-lived thread because the macOS permission
//! prompt blocks the caller until it is answered, and closed on another because stopping a stream
//! joins its capture thread; frames stop the moment the microphone is not
//! wanted, before either finishes.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ferryx_rd_app::{ClientSession, SessionError};
use ferryx_rd_proto::{ControlMessage, MicFrame, MicSinkState, MicState, MicStats, MicStatus};
use ferryx_rd_render::{
    AudioError, AudioInputEvent, AudioQueue, CpalAudioInput, VoiceProcessor, MIC_FRAME_SAMPLES,
    VOICE_PROCESSING_DELAY,
};
use ferryx_rd_voice::{VoiceEncoder, ENCODER_LOOKAHEAD};
use parking_lot::{Mutex, MutexGuard};
use serde::Serialize;

/// How long a failed or unplugged device waits before the next open attempt.
const DEVICE_RETRY: Duration = Duration::from_secs(1);
/// An open capture that delivers no frame for this long is lost, whatever its stream reported:
/// some audio servers go away without any error. A quiet room still delivers frames. It also
/// bounds how often a device that opens and stays dead is reopened.
const CAPTURE_STALL: Duration = Duration::from_secs(3);
/// Polls further apart than this mean nobody was watching (system sleep, a stalled session loop),
/// so that time does not count as a stall.
const STALL_WATCH_GAP: Duration = Duration::from_secs(1);
/// The host reports once a second which frame it played last. [`UNCONFIRMED_AUDIO`] it has not
/// confirmed for this long is not reaching it.
const DELIVERY_STALL: Duration = Duration::from_secs(3);
/// Ticks of continuous audio (1 s) that the host must miss before it counts as unreached.
const UNCONFIRMED_AUDIO: u64 = 100;
/// The first ticks of every stretch of audio do not count as missed: the host never plays a
/// stretch shorter than its jitter buffer (at most 120 ms), such as the single packets Opus sends
/// in silence.
const UNPLAYED_TICKS: u32 = 12;
/// Frames per level reading: 50 ms, so the meter updates at 20 Hz.
const LEVEL_FRAMES: u32 = 5;
const LEVEL_FLOOR_DB: f32 = -100.0;
const INPUT_EVENT_CAPACITY: usize = 8;

/// Why the viewer cannot use its microphone right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MicUnavailable {
    /// The host does not support `MIC_UPLINK`.
    PeerUnsupported,
    /// The host owner has not allowed guest microphones (or has not said yet).
    NotGranted,
    NotInstalled,
    NeedsUpdate,
    /// The host's virtual microphone is unsupported on its OS or failed.
    HostUnsupported,
    PermissionDenied,
    DeviceError,
    /// Another remote desktop pane holds the microphone; turning it on here takes it over.
    OtherPaneActive,
}

/// The host's receive-side readings from its latest `MicStats`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdMicStats {
    pub loss_permille: u16,
    pub fec_frames: u32,
    pub plc_frames: u32,
    pub buffered_ms: u16,
}

/// What the viewer shows for its microphone.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdMicState {
    pub available: bool,
    pub reason: Option<MicUnavailable>,
    pub enabled: bool,
    /// The host confirms that it receives this microphone's audio.
    pub reaching_host: bool,
    /// Input level in dBFS, updated at 20 Hz while the microphone is capturing.
    pub level_db: Option<f32>,
    /// Capture-to-host-playout latency from the host's latest `MicStats`.
    pub latency_ms: Option<f32>,
    /// Loss and concealment at the host, while capturing.
    pub stats: Option<RdMicStats>,
}

/// Where microphone frames and state go: the remote desktop session.
pub trait MicTransport: Send + Sync + 'static {
    fn send_mic_frame(&self, frame: &MicFrame) -> Result<(), SessionError>;
    fn send_mic_state(&self, enabled: bool) -> Result<(), SessionError>;
    /// The instant `MicFrame::capture_us` counts from.
    fn clock_epoch(&self) -> Result<Instant, SessionError>;
}

impl MicTransport for ClientSession {
    fn send_mic_frame(&self, frame: &MicFrame) -> Result<(), SessionError> {
        ClientSession::send_mic_frame(self, frame)
    }

    fn send_mic_state(&self, enabled: bool) -> Result<(), SessionError> {
        self.send_control(ControlMessage::MicState(MicState { enabled }))
    }

    fn clock_epoch(&self) -> Result<Instant, SessionError> {
        ClientSession::clock_epoch(self)
    }
}

/// Receives every 10 ms, 48 kHz mono capture frame on the capture worker thread.
pub type MicFrameSink = Box<dyn FnMut(&[f32; MIC_FRAME_SAMPLES]) + Send>;

/// Opens microphone capture. The returned input captures until it is dropped.
pub trait MicSource: Send + Sync + 'static {
    fn open(
        &self,
        device: Option<&str>,
        sink: MicFrameSink,
        events: SyncSender<AudioInputEvent>,
    ) -> Result<Box<dyn MicInput>, AudioError>;
}

pub trait MicInput: Send {
    /// The device's latest capture-to-callback latency, when it reports one.
    fn capture_latency(&self) -> Option<Duration>;
}

/// The OS microphone through CPAL.
pub struct CpalMicSource;

impl MicSource for CpalMicSource {
    fn open(
        &self,
        device: Option<&str>,
        sink: MicFrameSink,
        events: SyncSender<AudioInputEvent>,
    ) -> Result<Box<dyn MicInput>, AudioError> {
        let selected = match device {
            None => None,
            Some(name) => Some(
                CpalAudioInput::input_devices()?
                    .into_iter()
                    .find(|candidate| candidate.name().ok().as_deref() == Some(name))
                    .ok_or_else(|| AudioError::Device(format!("Microphone not found: {name}")))?,
            ),
        };
        Ok(Box::new(CpalAudioInput::start_with_events(
            selected.as_ref(),
            sink,
            events,
        )?))
    }
}

impl MicInput for CpalAudioInput {
    fn capture_latency(&self) -> Option<Duration> {
        self.status()
            .ok()
            .map(|status| status.capture_latency_us)
            .filter(|us| *us > 0)
            .map(|us| Duration::from_micros(u64::from(us)))
    }
}

/// Echo cancellation for one capture frame, in place. An error means the frame must not be sent.
trait NearEndProcessor: Send {
    fn clean(
        &mut self,
        frame: &mut [f32; MIC_FRAME_SAMPLES],
        capture_latency: Option<Duration>,
    ) -> Result<(), AudioError>;

    /// How far `clean` shifts the audio later.
    fn delay(&self) -> Duration {
        Duration::ZERO
    }
}

impl NearEndProcessor for VoiceProcessor {
    fn delay(&self) -> Duration {
        VOICE_PROCESSING_DELAY
    }

    fn clean(
        &mut self,
        frame: &mut [f32; MIC_FRAME_SAMPLES],
        capture_latency: Option<Duration>,
    ) -> Result<(), AudioError> {
        self.set_capture_latency(capture_latency);
        self.process(frame)
    }
}

/// Whether one capture may still send. Each frame holds it until the frame is sent, so closing it
/// waits out a frame in progress and every later frame is dropped before it is processed: nothing
/// leaves once the microphone stops being wanted, even while its device is still opening or
/// closing.
struct MicGate(Mutex<bool>);

impl MicGate {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(true)))
    }

    fn enter(&self) -> Option<MutexGuard<'_, bool>> {
        let open = self.0.lock();
        if *open {
            Some(open)
        } else {
            None
        }
    }

    fn is_open(&self) -> bool {
        *self.0.lock()
    }

    fn close(&self) {
        *self.0.lock() = false;
    }
}

/// The capture thread's pipeline: echo cancellation, level meter, Opus, send.
struct MicChain {
    transport: Arc<dyn MicTransport>,
    processor: Box<dyn NearEndProcessor>,
    encoder: Arc<Mutex<VoiceEncoder>>,
    epoch: Instant,
    capture_latency_us: Arc<AtomicU32>,
    level: Arc<AtomicU32>,
    level_energy: f64,
    level_frames: u32,
    gate: Arc<MicGate>,
    /// Frames this capture has delivered; what the stall watchdog reads.
    delivered: Arc<AtomicU64>,
    outbox: Arc<Outbox>,
    /// Ticks in a row that had audio for the host.
    stretch: u32,
}

impl MicChain {
    /// Counts a tick with audio for the host, whether it left or was lost on the way out.
    fn count_audio(&mut self) {
        self.stretch = self.stretch.saturating_add(1);
        if self.stretch > UNPLAYED_TICKS {
            self.outbox.unconfirmed.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn frame(&mut self, pcm: &[f32; MIC_FRAME_SAMPLES]) {
        let gate = Arc::clone(&self.gate);
        let Some(_open) = gate.enter() else {
            return;
        };
        self.delivered.fetch_add(1, Ordering::Relaxed);
        let latency =
            Duration::from_micros(u64::from(self.capture_latency_us.load(Ordering::Relaxed)));
        // Voice processing and the codec shift the sound later without moving any timestamp, so
        // the capture time is dated earlier by as much and the latency the host reports holds.
        let shifted = latency + self.processor.delay() + ENCODER_LOOKAHEAD;
        let captured_at = Instant::now().checked_sub(shifted).unwrap_or(self.epoch);
        self.meter(pcm);
        let mut frame = *pcm;
        if let Err(error) = self
            .processor
            .clean(&mut frame, (!latency.is_zero()).then_some(latency))
        {
            // An unprocessed frame could carry the host's own audio back to it, so the tick is
            // lost instead.
            tracing::debug!(%error, "microphone frame dropped: voice processing failed");
            self.encoder.lock().skip_tick();
            self.count_audio();
            return;
        }
        let encoded = self.encoder.lock().encode_10ms(&frame);
        let tick = match encoded {
            Ok(tick) => tick,
            Err(error) => {
                tracing::debug!(%error, "microphone frame dropped: Opus encode failed");
                self.count_audio();
                return;
            }
        };
        let Some(opus) = tick.opus else {
            self.stretch = 0;
            return;
        };
        self.count_audio();
        let frame = MicFrame {
            frame_seq: tick.frame_seq,
            flags: tick.flags,
            capture_us: captured_at
                .saturating_duration_since(self.epoch)
                .as_micros() as u64,
            opus,
        };
        self.outbox
            .sent
            .store(u64::from(frame.frame_seq) + 1, Ordering::Relaxed);
        if let Err(error) = self.transport.send_mic_frame(&frame) {
            tracing::debug!(%error, "microphone frame not sent");
        }
    }

    fn meter(&mut self, pcm: &[f32; MIC_FRAME_SAMPLES]) {
        self.level_energy += pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
        self.level_frames += 1;
        if self.level_frames < LEVEL_FRAMES {
            return;
        }
        let mean = self.level_energy / f64::from(self.level_frames * MIC_FRAME_SAMPLES as u32);
        let db = (10.0 * mean.log10()) as f32;
        let db = if db.is_finite() {
            db.max(LEVEL_FLOOR_DB)
        } else {
            LEVEL_FLOOR_DB
        };
        self.level.store(db.to_bits(), Ordering::Relaxed);
        self.level_energy = 0.0;
        self.level_frames = 0;
    }
}

/// Watches that an audio stream keeps running, by the count of what it delivered or played.
pub(crate) struct StallWatch {
    /// The count as of the last poll that saw it move.
    seen: u64,
    /// Since when a watching poll has seen no movement.
    quiet_since: Instant,
    polled_at: Instant,
}

impl StallWatch {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            seen: 0,
            quiet_since: now,
            polled_at: now,
        }
    }

    /// `None` when `count` moved since the last poll, else for how long it has stood still.
    pub(crate) fn poll(&mut self, count: u64, now: Instant) -> Option<Duration> {
        let unwatched = now.saturating_duration_since(self.polled_at) > STALL_WATCH_GAP;
        self.polled_at = now;
        let moved = count != self.seen;
        self.seen = count;
        if moved || unwatched {
            self.quiet_since = now;
        }
        (!moved).then(|| now.saturating_duration_since(self.quiet_since))
    }
}

/// What the capture threads count for [`Delivery`].
#[derive(Default)]
struct Outbox {
    /// `frame_seq` after the last frame handed to the transport.
    sent: AtomicU64,
    /// Ticks of continuous audio since the host last confirmed any.
    unconfirmed: AtomicU64,
}

/// Whether the audio of the current capture arrives at the host, by the last frame it reports.
struct Delivery {
    outbox: Arc<Outbox>,
    /// `sent` when the last capture closed: the host must report more than that.
    sent_before: u64,
    /// `frame_seq` after the last frame the host reported.
    received: u64,
    /// `received` as of the last poll.
    seen: u64,
    watch: StallWatch,
    confirmed: bool,
}

impl Delivery {
    fn new(now: Instant) -> Self {
        Self {
            outbox: Arc::default(),
            sent_before: 0,
            received: 0,
            seen: 0,
            watch: StallWatch::new(now),
            confirmed: false,
        }
    }

    fn poll(&mut self, now: Instant) {
        if self.received != self.seen {
            self.seen = self.received;
            self.outbox.unconfirmed.store(0, Ordering::Relaxed);
        }
        if self.outbox.unconfirmed.load(Ordering::Relaxed) < UNCONFIRMED_AUDIO {
            self.watch = StallWatch::new(now);
        }
        let quiet = self.watch.poll(self.received, now);
        self.confirmed =
            self.received > self.sent_before && quiet.is_none_or(|quiet| quiet < DELIVERY_STALL);
    }

    fn capture_closed(&mut self) {
        self.sent_before = self.outbox.sent.load(Ordering::Relaxed);
        self.outbox.unconfirmed.store(0, Ordering::Relaxed);
        self.confirmed = false;
    }
}

struct Capture {
    input: Box<dyn MicInput>,
    events: Receiver<AudioInputEvent>,
    delivered: Arc<AtomicU64>,
    watch: StallWatch,
}

struct OpenFailure {
    reason: MicUnavailable,
    message: String,
}

impl From<AudioError> for OpenFailure {
    fn from(error: AudioError) -> Self {
        let reason = match error {
            AudioError::PermissionDenied => MicUnavailable::PermissionDenied,
            _ => MicUnavailable::DeviceError,
        };
        Self {
            reason,
            message: error.to_string(),
        }
    }
}

/// Everything an open needs, moved onto the opening thread.
struct OpenJob {
    transport: Arc<dyn MicTransport>,
    source: Arc<dyn MicSource>,
    playback: AudioQueue,
    encoder: Arc<Mutex<VoiceEncoder>>,
    device: Option<String>,
    capture_latency_us: Arc<AtomicU32>,
    level: Arc<AtomicU32>,
    gate: Arc<MicGate>,
    outbox: Arc<Outbox>,
}

impl OpenJob {
    /// `None` when the microphone stopped being wanted while it opened: whatever was opened is
    /// closed here, on the opening thread.
    fn run(self) -> Option<Result<Capture, OpenFailure>> {
        let gate = Arc::clone(&self.gate);
        if !gate.is_open() {
            return None;
        }
        let result = self.open();
        gate.is_open().then_some(result)
    }

    fn open(self) -> Result<Capture, OpenFailure> {
        let processor = VoiceProcessor::new(&self.playback)?;
        let epoch = self.transport.clock_epoch().map_err(|error| OpenFailure {
            reason: MicUnavailable::DeviceError,
            message: error.to_string(),
        })?;
        let delivered = Arc::new(AtomicU64::new(0));
        let mut chain = MicChain {
            transport: self.transport,
            processor: Box::new(processor),
            encoder: self.encoder,
            epoch,
            capture_latency_us: self.capture_latency_us,
            level: self.level,
            level_energy: 0.0,
            level_frames: 0,
            gate: self.gate,
            delivered: Arc::clone(&delivered),
            outbox: self.outbox,
            stretch: 0,
        };
        let (events_tx, events) = mpsc::sync_channel(INPUT_EVENT_CAPACITY);
        let input = self.source.open(
            self.device.as_deref(),
            Box::new(move |pcm: &[f32; MIC_FRAME_SAMPLES]| chain.frame(pcm)),
            events_tx,
        )?;
        Ok(Capture {
            input,
            events,
            delivered,
            watch: StallWatch::new(Instant::now()),
        })
    }
}

enum StateSend {
    /// The switch, and the link it was turned on.
    State(bool, u64),
    #[cfg(any(test, feature = "test-support"))]
    Flush(SyncSender<()>),
}

/// Tells the host the viewer's switch, in order, on a thread of its own: the control channel can
/// stall with its link, and nothing that holds a microphone or switchboard lock may wait for it.
/// A state queued for a link that has since dropped is discarded: the new host session starts
/// with the switch off.
fn spawn_state_sender(
    transport: Arc<dyn MicTransport>,
    link: Arc<AtomicU64>,
) -> mpsc::Sender<StateSend> {
    let (states, pending) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("ferryx-rd-mic-state".to_owned())
        .spawn(move || {
            while let Ok(message) = pending.recv() {
                match message {
                    StateSend::State(_, queued_on) if queued_on != link.load(Ordering::SeqCst) => {}
                    StateSend::State(enabled, _) => {
                        if let Err(error) = transport.send_mic_state(enabled) {
                            tracing::debug!(%error, enabled, "microphone state not sent");
                        }
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    StateSend::Flush(done) => drop(done.send(())),
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "remote desktop microphone state thread failed");
    }
    states
}

/// The microphone of one remote desktop session.
pub struct RdMicUplink {
    transport: Arc<dyn MicTransport>,
    states: mpsc::Sender<StateSend>,
    /// Counts dropped links.
    link: Arc<AtomicU64>,
    source: Arc<dyn MicSource>,
    /// The session's playback queue; its renderer feeds the echo canceller.
    playback: AudioQueue,
    /// Lives as long as the session, so `frame_seq` never restarts.
    encoder: Arc<Mutex<VoiceEncoder>>,
    peer_supported: bool,
    status: Option<MicStatus>,
    enabled: bool,
    device: Option<String>,
    capture: Option<Capture>,
    opening: Option<Receiver<Result<Capture, OpenFailure>>>,
    /// The gate of the capture or open in flight; closed the moment the microphone is not wanted.
    gate: Option<Arc<MicGate>>,
    /// Threads stopping captures the uplink let go of.
    closing: Vec<JoinHandle<()>>,
    failure: Option<MicUnavailable>,
    retry_at: Option<Instant>,
    capture_latency_us: Arc<AtomicU32>,
    /// `f32` dBFS bits; NaN while no reading exists.
    level: Arc<AtomicU32>,
    latency_us: Option<u64>,
    stats: Option<RdMicStats>,
    delivery: Delivery,
}

impl RdMicUplink {
    pub fn new(
        transport: Arc<dyn MicTransport>,
        source: Arc<dyn MicSource>,
        playback: AudioQueue,
        peer_supported: bool,
    ) -> Result<Self, ferryx_rd_voice::Error> {
        let link = Arc::new(AtomicU64::new(0));
        Ok(Self {
            states: spawn_state_sender(Arc::clone(&transport), Arc::clone(&link)),
            link,
            transport,
            source,
            playback,
            encoder: Arc::new(Mutex::new(VoiceEncoder::new()?)),
            peer_supported,
            status: None,
            enabled: false,
            device: None,
            capture: None,
            opening: None,
            gate: None,
            closing: Vec::new(),
            failure: None,
            retry_at: None,
            capture_latency_us: Arc::new(AtomicU32::new(0)),
            level: Arc::new(AtomicU32::new(f32::NAN.to_bits())),
            latency_us: None,
            stats: None,
            delivery: Delivery::new(Instant::now()),
        })
    }

    /// The viewer's microphone switch.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// False while the host side rules the microphone out, so the switch cannot be turned on.
    pub fn host_allows(&self) -> bool {
        self.host_reason().is_none()
    }

    /// Turns the viewer's switch. Off at every session start; turning it on is ignored while the
    /// host side rules the microphone out.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled || (enabled && !self.host_allows()) {
            return;
        }
        self.enabled = enabled;
        if enabled {
            self.failure = None;
            self.retry_at = None;
        }
        self.send_state();
        self.reconcile(Instant::now());
    }

    /// Selects the input device by name; `None` follows the system default.
    pub fn set_device(&mut self, device: Option<String>) {
        if self.device == device {
            return;
        }
        self.device = device;
        self.failure = None;
        self.retry_at = None;
        self.close_capture();
        self.reconcile(Instant::now());
    }

    pub fn on_status(&mut self, status: MicStatus) {
        self.status = Some(status);
        self.reconcile(Instant::now());
    }

    pub fn on_stats(&mut self, stats: &MicStats, latency_us: Option<u64>) {
        self.latency_us = latency_us;
        // Before the host has played a frame it reports zeros.
        if stats.last_capture_us > 0 {
            self.delivery.received = u64::from(stats.last_frame_seq) + 1;
        }
        self.stats = Some(RdMicStats {
            loss_permille: stats.loss_permille,
            fec_frames: stats.fec_frames,
            plc_frames: stats.plc_frames,
            buffered_ms: stats.buffered_ms,
        });
    }

    /// The link to the host dropped (`peer_supported == false` while reconnecting) or came back.
    /// A dropped link forgets the host's grant and turns the switch off. A restored one waits for
    /// the new host session's `MicStatus`, which may already have arrived.
    pub fn reset_link(&mut self, peer_supported: bool) {
        self.peer_supported = peer_supported;
        if !peer_supported {
            self.status = None;
            self.link.fetch_add(1, Ordering::SeqCst);
        }
        self.reconcile(Instant::now());
    }

    /// Collects a finished open, device events and the capture latency, watches that frames keep
    /// arriving, and retries a failed device. Never blocks.
    pub fn poll(&mut self, now: Instant) {
        if let Some(opening) = &self.opening {
            match opening.try_recv() {
                Ok(result) => {
                    self.opening = None;
                    self.apply_open(result, now);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.opening = None;
                    self.gate = None;
                    self.fail(MicUnavailable::DeviceError, now);
                }
            }
        }
        let mut lost = None;
        if let Some(capture) = &mut self.capture {
            while let Ok(event) = capture.events.try_recv() {
                match event {
                    AudioInputEvent::Disconnected(message) => {
                        lost = Some((MicUnavailable::DeviceError, message));
                    }
                    AudioInputEvent::PermissionDenied(message) => {
                        lost = Some((MicUnavailable::PermissionDenied, message));
                    }
                    AudioInputEvent::Error(message) => {
                        tracing::debug!(%message, "remote desktop microphone stream error");
                    }
                }
            }
            let latency = capture.input.capture_latency().unwrap_or_default();
            self.capture_latency_us.store(
                u32::try_from(latency.as_micros()).unwrap_or(u32::MAX),
                Ordering::Relaxed,
            );
            let delivered = capture.delivered.load(Ordering::Relaxed);
            match capture.watch.poll(delivered, now) {
                None => {
                    // Audio flows, so an earlier failure of this microphone is over.
                    self.failure = None;
                    self.retry_at = None;
                }
                Some(quiet) if quiet >= CAPTURE_STALL => {
                    lost.get_or_insert_with(|| {
                        (
                            MicUnavailable::DeviceError,
                            "the device stopped delivering audio".to_owned(),
                        )
                    });
                }
                Some(_) => {}
            }
            self.delivery.poll(now);
        }
        if let Some((reason, message)) = lost {
            tracing::warn!(%message, "remote desktop microphone disconnected");
            self.close_capture();
            self.fail(reason, now);
        }
        self.reconcile(now);
    }

    /// The device's capture-to-callback latency, the first part of every reported latency; zero
    /// while the device reports none.
    pub(crate) fn capture_latency(&self) -> Duration {
        Duration::from_micros(u64::from(self.capture_latency_us.load(Ordering::Relaxed)))
    }

    pub fn state(&self) -> RdMicState {
        let reason = self.reason();
        let level = f32::from_bits(self.level.load(Ordering::Relaxed));
        RdMicState {
            available: reason.is_none(),
            reason,
            enabled: self.enabled,
            reaching_host: self.capture.is_some() && self.delivery.confirmed,
            level_db: (self.capture.is_some() && !level.is_nan()).then_some(level),
            latency_ms: self
                .latency_us
                .filter(|_| self.capture.is_some())
                .map(|us| us as f32 / 1000.0),
            stats: self.stats.filter(|_| self.capture.is_some()),
        }
    }

    fn host_reason(&self) -> Option<MicUnavailable> {
        if !self.peer_supported {
            return Some(MicUnavailable::PeerUnsupported);
        }
        let Some(status) = self.status else {
            return Some(MicUnavailable::NotGranted);
        };
        match status.sink {
            // Said first: allowing the microphone on such a host would change nothing.
            MicSinkState::Unsupported => Some(MicUnavailable::HostUnsupported),
            _ if !status.granted => Some(MicUnavailable::NotGranted),
            MicSinkState::Ready => None,
            MicSinkState::NotInstalled => Some(MicUnavailable::NotInstalled),
            MicSinkState::NeedsUpdate => Some(MicUnavailable::NeedsUpdate),
            MicSinkState::Failed => Some(MicUnavailable::HostUnsupported),
        }
    }

    fn reason(&self) -> Option<MicUnavailable> {
        self.host_reason().or(self.failure)
    }

    fn send_state(&self) {
        if !self.peer_supported {
            return;
        }
        if self
            .states
            .send(StateSend::State(
                self.enabled,
                self.link.load(Ordering::SeqCst),
            ))
            .is_err()
        {
            tracing::debug!(enabled = self.enabled, "microphone state not sent");
        }
    }

    fn reconcile(&mut self, now: Instant) {
        if self.enabled && !self.host_allows() {
            self.enabled = false;
            self.send_state();
        }
        if !self.enabled {
            // A device that failed is tried afresh by the next switch on; a refused permission
            // stays shown until then.
            if self.failure == Some(MicUnavailable::DeviceError) {
                self.failure = None;
                self.retry_at = None;
            }
            self.close_capture();
            return;
        }
        if self.capture.is_some() || self.opening.is_some() {
            return;
        }
        if self.failure.is_some() && self.retry_at.is_some_and(|at| now < at) {
            return;
        }
        self.start_open(now);
    }

    fn start_open(&mut self, now: Instant) {
        let gate = MicGate::new();
        let job = OpenJob {
            transport: Arc::clone(&self.transport),
            source: Arc::clone(&self.source),
            playback: self.playback.clone(),
            encoder: Arc::clone(&self.encoder),
            device: self.device.clone(),
            capture_latency_us: Arc::clone(&self.capture_latency_us),
            level: Arc::clone(&self.level),
            gate: Arc::clone(&gate),
            outbox: Arc::clone(&self.delivery.outbox),
        };
        let (done, opening) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("ferryx-rd-mic-open".to_owned())
            .spawn(move || {
                if let Some(result) = job.run() {
                    // The uplink may be gone; a capture nobody receives is dropped here.
                    let _ = done.send(result);
                }
            });
        match spawned {
            Ok(_) => {
                self.opening = Some(opening);
                self.gate = Some(gate);
            }
            Err(error) => {
                tracing::warn!(%error, "remote desktop microphone open thread failed");
                self.fail(MicUnavailable::DeviceError, now);
            }
        }
    }

    fn apply_open(&mut self, result: Result<Capture, OpenFailure>, now: Instant) {
        match result {
            // A failure stays shown until the new capture delivers audio.
            Ok(mut capture) => {
                capture.watch = StallWatch::new(now);
                self.capture = Some(capture);
            }
            Err(failure) => {
                self.gate = None;
                tracing::warn!(message = %failure.message, "remote desktop microphone unavailable");
                self.fail(failure.reason, now);
            }
        }
    }

    fn fail(&mut self, reason: MicUnavailable, now: Instant) {
        self.failure = Some(reason);
        self.retry_at = Some(now + DEVICE_RETRY);
        // Only the viewer asks for a refused permission again.
        if reason == MicUnavailable::PermissionDenied {
            self.enabled = false;
            self.send_state();
        }
    }

    /// Stops the capture and any open in flight. Frames stop at once; the streams close on a
    /// thread of their own.
    fn close_capture(&mut self) {
        if let Some(gate) = self.gate.take() {
            // Waits out a frame in progress, so the encoder is free before the gap is marked.
            gate.close();
            self.encoder.lock().mark_gap();
        }
        let opening = self.opening.take();
        let capture = self.capture.take();
        if opening.is_some() || capture.is_some() {
            self.retire(opening, capture);
        }
        self.capture_latency_us.store(0, Ordering::Relaxed);
        self.level.store(f32::NAN.to_bits(), Ordering::Relaxed);
        self.latency_us = None;
        self.stats = None;
        self.delivery.capture_closed();
    }

    /// Stopping a stream joins its capture thread, which can take a while, so it never runs on
    /// the viewer's receive loop. An open still in flight sees its closed gate and closes what it
    /// opened itself.
    fn retire(
        &mut self,
        opening: Option<Receiver<Result<Capture, OpenFailure>>>,
        capture: Option<Capture>,
    ) {
        self.closing.retain(|closer| !closer.is_finished());
        let closed = std::thread::Builder::new()
            .name("ferryx-rd-mic-close".to_owned())
            .spawn(move || drop((opening, capture)));
        match closed {
            Ok(closer) => self.closing.push(closer),
            Err(error) => {
                tracing::warn!(%error, "remote desktop microphone closed on the caller's thread");
            }
        }
    }

    /// Waits for an open in flight and for every close, so tests observe their results without
    /// polling.
    /// Waits until every state queued so far was handed to the transport.
    #[cfg(any(test, feature = "test-support"))]
    pub fn flush_states(&self) {
        let (done, flushed) = mpsc::sync_channel(1);
        self.states
            .send(StateSend::Flush(done))
            .expect("the state thread runs");
        flushed
            .recv_timeout(Duration::from_secs(10))
            .expect("microphone states were not sent");
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn settle(&mut self, now: Instant) {
        self.flush_states();
        if let Some(opening) = self.opening.take() {
            let result = opening
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("microphone open did not finish"));
            self.apply_open(result, now);
        }
        for closer in self.closing.drain(..) {
            closer.join().expect("microphone close panicked");
        }
    }
}

impl Drop for RdMicUplink {
    fn drop(&mut self) {
        self.close_capture();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use ferryx_rd_voice::{FrameKind, PushOutcome, VoiceDecoder, MIC_FLAG_TALKSPURT_START};

    /// A loopback host: records every state change and frame the viewer sends.
    pub(crate) struct LoopbackHost {
        epoch: Instant,
        frames: Mutex<Vec<MicFrame>>,
        states: Mutex<Vec<bool>>,
    }

    impl LoopbackHost {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                epoch: Instant::now(),
                frames: Mutex::new(Vec::new()),
                states: Mutex::new(Vec::new()),
            })
        }

        pub(crate) fn frames(&self) -> Vec<MicFrame> {
            self.frames.lock().clone()
        }

        pub(crate) fn states(&self) -> Vec<bool> {
            self.states.lock().clone()
        }
    }

    impl MicTransport for LoopbackHost {
        fn send_mic_frame(&self, frame: &MicFrame) -> Result<(), SessionError> {
            self.frames.lock().push(frame.clone());
            Ok(())
        }

        fn send_mic_state(&self, enabled: bool) -> Result<(), SessionError> {
            self.states.lock().push(enabled);
            Ok(())
        }

        fn clock_epoch(&self) -> Result<Instant, SessionError> {
            Ok(self.epoch)
        }
    }

    #[derive(Default)]
    pub(crate) struct FakeMicState {
        /// The newest stream's sink and events, tagged with its open number.
        sink: Mutex<Option<(usize, MicFrameSink)>>,
        events: Mutex<Option<(usize, SyncSender<AudioInputEvent>)>>,
        opens: AtomicUsize,
        deny_permission: std::sync::atomic::AtomicBool,
        /// Set by `hold_next_open`: (stream started, release the open).
        hold: Mutex<Option<(SyncSender<()>, Receiver<()>)>>,
        /// Set by `watch_close`: told whenever a capture stream closes.
        closed: Mutex<Option<SyncSender<()>>>,
    }

    /// A microphone driven by the test: frames are delivered synchronously by `push`.
    #[derive(Default, Clone)]
    pub(crate) struct FakeMic(Arc<FakeMicState>);

    struct FakeInput(Arc<FakeMicState>, usize);

    impl Drop for FakeInput {
        fn drop(&mut self) {
            // An old stream closes on its own thread, possibly after a newer one opened.
            let own = self.1;
            self.0.sink.lock().take_if(|(open, _)| *open == own);
            self.0.events.lock().take_if(|(open, _)| *open == own);
            if let Some(closed) = self.0.closed.lock().as_ref() {
                // The test may have stopped listening.
                closed.try_send(()).ok();
            }
        }
    }

    impl MicInput for FakeInput {
        fn capture_latency(&self) -> Option<Duration> {
            None
        }
    }

    impl MicSource for FakeMic {
        fn open(
            &self,
            _device: Option<&str>,
            sink: MicFrameSink,
            events: SyncSender<AudioInputEvent>,
        ) -> Result<Box<dyn MicInput>, AudioError> {
            let open = self.0.opens.fetch_add(1, Ordering::SeqCst);
            if self.0.deny_permission.load(Ordering::SeqCst) {
                return Err(AudioError::PermissionDenied);
            }
            *self.0.sink.lock() = Some((open, sink));
            *self.0.events.lock() = Some((open, events));
            let input = Box::new(FakeInput(Arc::clone(&self.0), open));
            let hold = self.0.hold.lock().take();
            if let Some((started, release)) = hold {
                // Like a device whose stream already runs while the open has not returned yet.
                started.send(()).expect("the test waits for the stream");
                release.recv().expect("the test releases the open");
            }
            Ok(input)
        }
    }

    impl FakeMic {
        /// Makes the next open start its stream, report it, and then wait for the returned release
        /// before it returns.
        pub(crate) fn hold_next_open(&self) -> (Receiver<()>, SyncSender<()>) {
            let (started_tx, started) = mpsc::sync_channel(1);
            let (release, release_rx) = mpsc::sync_channel(1);
            *self.0.hold.lock() = Some((started_tx, release_rx));
            (started, release)
        }

        /// Reports every capture stream that closes from now on.
        pub(crate) fn watch_close(&self) -> Receiver<()> {
            let (closed_tx, closed) = mpsc::sync_channel(4);
            *self.0.closed.lock() = Some(closed_tx);
            closed
        }

        pub(crate) fn opens(&self) -> usize {
            self.0.opens.load(Ordering::SeqCst)
        }

        pub(crate) fn is_open(&self) -> bool {
            self.0.sink.lock().is_some()
        }

        /// Delivers `count` frames starting at frame index `first`; false when no stream is open.
        pub(crate) fn push(
            &self,
            first: usize,
            count: usize,
            signal: fn(usize) -> [f32; MIC_FRAME_SAMPLES],
        ) -> bool {
            let mut sink = self.0.sink.lock();
            let Some((_, sink)) = sink.as_mut() else {
                return false;
            };
            for index in first..first + count {
                sink(&signal(index));
            }
            true
        }

        pub(crate) fn unplug(&self) {
            self.report(AudioInputEvent::Disconnected("device removed".to_owned()));
        }

        /// A stream error that does not say the device went away.
        pub(crate) fn stream_error(&self) {
            self.report(AudioInputEvent::Error("POLLERR".to_owned()));
        }

        /// The operating system refuses the microphone to a running stream.
        pub(crate) fn refuse(&self) {
            self.report(AudioInputEvent::PermissionDenied(
                "Access is denied. (0x80070005)".to_owned(),
            ));
        }

        fn report(&self, event: AudioInputEvent) {
            let (_, events) = self.0.events.lock().clone().expect("stream open");
            events.send(event).unwrap();
        }
    }

    /// A talker: 140 Hz voice with harmonics at -20 dBFS, four syllables a second.
    pub(crate) fn speech(frame: usize) -> [f32; MIC_FRAME_SAMPLES] {
        std::array::from_fn(|i| {
            let t = (frame * MIC_FRAME_SAMPLES + i) as f32 / 48_000.0;
            let syllable = (std::f32::consts::TAU * 2.0 * t).sin().abs();
            let voice: f32 = (1..=4)
                .map(|h| (std::f32::consts::TAU * 140.0 * h as f32 * t).sin() / h as f32)
                .sum();
            0.1 * syllable * voice
        })
    }

    /// A 1 kHz tone at amplitude 0.1: -23 dBFS.
    fn tone(frame: usize) -> [f32; MIC_FRAME_SAMPLES] {
        std::array::from_fn(|i| {
            let t = (frame * MIC_FRAME_SAMPLES + i) as f32 / 48_000.0;
            0.1 * (std::f32::consts::TAU * 1_000.0 * t).sin()
        })
    }

    pub(crate) fn uplink(peer_supported: bool) -> (RdMicUplink, Arc<LoopbackHost>, FakeMic) {
        let host = LoopbackHost::new();
        let mic = FakeMic::default();
        let uplink = RdMicUplink::new(
            Arc::clone(&host) as Arc<dyn MicTransport>,
            Arc::new(mic.clone()),
            AudioQueue::default(),
            peer_supported,
        )
        .unwrap();
        (uplink, host, mic)
    }

    pub(crate) fn granted(sink: MicSinkState) -> MicStatus {
        MicStatus {
            granted: true,
            sink,
            active_guests: 0,
        }
    }

    /// Enabled, granted and capturing.
    fn running() -> (RdMicUplink, Arc<LoopbackHost>, FakeMic, Instant) {
        let (mut uplink, host, mic) = uplink(true);
        let now = Instant::now();
        uplink.on_status(granted(MicSinkState::Ready));
        uplink.set_enabled(true);
        uplink.settle(now);
        assert!(mic.is_open());
        (uplink, host, mic, now)
    }

    #[test]
    fn remote_desktop_mic_sends_nothing_before_the_host_grants_it() {
        let (mut uplink, host, mic) = uplink(true);
        let now = Instant::now();
        uplink.set_enabled(true);
        assert!(
            !uplink.enabled(),
            "the switch cannot be turned on before the grant"
        );
        uplink.flush_states();
        assert!(host.states().is_empty());
        assert_eq!(uplink.state().reason, Some(MicUnavailable::NotGranted));
        uplink.on_status(MicStatus {
            granted: false,
            sink: MicSinkState::Ready,
            active_guests: 0,
        });
        uplink.settle(now);
        uplink.poll(now);
        assert_eq!(mic.opens(), 0, "no capture stream before the grant");
        assert!(!mic.push(0, 10, speech));
        assert!(host.frames().is_empty());

        uplink.on_status(granted(MicSinkState::Ready));
        uplink.settle(now);
        assert_eq!(mic.opens(), 0, "a late grant never turns the microphone on");
        assert!(!uplink.enabled());

        uplink.set_enabled(true);
        uplink.settle(now);
        uplink.flush_states();
        assert_eq!(host.states(), vec![true]);
        assert_eq!(mic.opens(), 1);
        assert!(uplink.state().available);
        assert!(mic.push(0, 100, speech));
        let frames = host.frames();
        // One second of speech: a frame every 10 ms tick except those DTX suppressed.
        assert!(
            frames.len() >= 50 && frames.len() <= 100,
            "{} frames",
            frames.len()
        );
        assert_eq!(frames[0].flags, MIC_FLAG_TALKSPURT_START);
        for pair in frames.windows(2) {
            assert!(pair[1].frame_seq > pair[0].frame_seq);
            if pair[1].frame_seq != pair[0].frame_seq + 1 {
                assert_eq!(
                    pair[1].flags, MIC_FLAG_TALKSPURT_START,
                    "a DTX gap starts a talkspurt"
                );
            }
            assert!(pair[1].capture_us >= pair[0].capture_us);
        }
        assert!(frames.last().unwrap().frame_seq < 100);

        // The loopback host plays every frame back as it arrives, 10 ms apart.
        let mut decoder = VoiceDecoder::new().unwrap();
        let mut decoded = 0;
        let mut energy = 0.0f64;
        let mut pull = |decoder: &mut VoiceDecoder| {
            let pcm = decoder.pull_10ms();
            if decoder.stats().last_pull == FrameKind::Decoded {
                decoded += 1;
                energy += pcm.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>();
            }
        };
        for frame in &frames {
            let arrival = u64::from(frame.frame_seq) * 10_000;
            let outcome = decoder.push(
                frame.frame_seq,
                frame.flags,
                frame.capture_us,
                frame.opus.clone(),
                arrival,
            );
            assert_eq!(outcome, PushOutcome::Accepted);
            pull(&mut decoder);
        }
        for _ in 0..20 {
            pull(&mut decoder);
        }
        assert!(decoded > 0 && energy > 0.0, "decoded {decoded} frames");
        assert_eq!(decoder.stats().invalid_packets, 0);
    }

    #[test]
    fn remote_desktop_mic_disable_stops_frames_and_closes_capture() {
        let (mut uplink, host, mic, _) = running();
        assert!(mic.push(0, 20, speech));
        let sent = host.frames().len();
        assert!(sent > 0);
        uplink.set_enabled(false);
        uplink.flush_states();
        assert_eq!(host.states(), vec![true, false]);
        // The stream may still be closing; its frames are already held back.
        mic.push(20, 20, speech);
        assert_eq!(host.frames().len(), sent);
        uplink.settle(Instant::now());
        assert!(
            !mic.is_open(),
            "the capture stream closes when the microphone is off"
        );
        assert!(!mic.push(20, 20, speech));
        assert_eq!(host.frames().len(), sent);
        let state = uplink.state();
        assert!(!state.enabled);
        assert_eq!(state.level_db, None);
    }

    /// Starts the microphone, then runs `stop` while the device open is still in flight but its
    /// stream already delivers frames. Not one frame may leave after `stop`, and the late capture
    /// must close.
    fn stop_during_an_open(stop: impl FnOnce(&mut Option<RdMicUplink>)) {
        let (uplink, host, mic) = uplink(true);
        let (started, release) = mic.hold_next_open();
        let closed = mic.watch_close();
        let mut uplink = Some(uplink);
        let live = uplink.as_mut().unwrap();
        live.on_status(granted(MicSinkState::Ready));
        live.set_enabled(true);
        started
            .recv_timeout(Duration::from_secs(10))
            .expect("the open started the stream");
        assert!(mic.push(0, 30, speech));
        let before = host.frames().len();
        assert!(before > 0, "frames flow while the microphone is wanted");

        stop(&mut uplink);
        assert!(mic.push(30, 50, speech), "the stream still runs");
        assert_eq!(
            host.frames().len(),
            before,
            "a frame left after the microphone stopped"
        );

        release.send(()).unwrap();
        closed
            .recv_timeout(Duration::from_secs(10))
            .expect("the late capture closes");
        assert!(!mic.is_open());
        if let Some(uplink) = uplink.as_mut() {
            uplink.poll(Instant::now());
            assert!(!mic.is_open(), "the late capture is not adopted");
        }
        assert_eq!(mic.opens(), 1);
        assert_eq!(host.frames().len(), before);
    }

    #[test]
    fn remote_desktop_mic_disable_during_an_open_sends_nothing() {
        stop_during_an_open(|uplink| uplink.as_mut().unwrap().set_enabled(false));
    }

    #[test]
    fn remote_desktop_mic_revoke_during_an_open_sends_nothing() {
        stop_during_an_open(|uplink| {
            uplink.as_mut().unwrap().on_status(MicStatus {
                granted: false,
                sink: MicSinkState::Ready,
                active_guests: 0,
            })
        });
    }

    #[test]
    fn remote_desktop_mic_session_end_during_an_open_sends_nothing() {
        stop_during_an_open(|uplink| drop(uplink.take()));
    }

    /// Rejects the frame of one tick, as a failing echo canceller would.
    struct RejectTick {
        tick: usize,
        rejected: usize,
    }

    impl NearEndProcessor for RejectTick {
        fn clean(
            &mut self,
            _frame: &mut [f32; MIC_FRAME_SAMPLES],
            _capture_latency: Option<Duration>,
        ) -> Result<(), AudioError> {
            let tick = self.tick;
            self.tick += 1;
            if tick == self.rejected {
                Err(AudioError::Device("echo canceller failed".to_owned()))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn remote_desktop_mic_counts_a_rejected_tick_and_sends_none_of_it() {
        let host = LoopbackHost::new();
        let mut chain = MicChain {
            transport: Arc::clone(&host) as Arc<dyn MicTransport>,
            processor: Box::new(RejectTick {
                tick: 0,
                rejected: 5,
            }),
            encoder: Arc::new(Mutex::new(VoiceEncoder::new().unwrap())),
            epoch: host.epoch,
            capture_latency_us: Arc::new(AtomicU32::new(0)),
            level: Arc::new(AtomicU32::new(f32::NAN.to_bits())),
            level_energy: 0.0,
            level_frames: 0,
            gate: MicGate::new(),
            delivered: Arc::new(AtomicU64::new(0)),
            outbox: Arc::default(),
            stretch: 0,
        };
        for tick in 0..12 {
            chain.frame(&tone(tick));
        }
        let frames = host.frames();
        let seqs: Vec<u32> = frames.iter().map(|frame| frame.frame_seq).collect();
        assert_eq!(seqs, [0, 1, 2, 3, 4, 6, 7, 8, 9, 10, 11]);
        assert_eq!(
            frames[5].flags, MIC_FLAG_TALKSPURT_START,
            "the tick after the lost one starts a talkspurt"
        );
    }

    /// Holds the first frame inside the echo canceller until the test releases it.
    struct HoldFrame {
        entered: SyncSender<()>,
        release: Receiver<()>,
    }

    impl NearEndProcessor for HoldFrame {
        fn clean(
            &mut self,
            _frame: &mut [f32; MIC_FRAME_SAMPLES],
            _capture_latency: Option<Duration>,
        ) -> Result<(), AudioError> {
            // The test listens for the first frame only.
            if self.entered.try_send(()).is_ok() {
                self.release.recv().expect("the test releases the frame");
            }
            Ok(())
        }
    }

    #[test]
    fn remote_desktop_mic_close_during_a_frame_lets_it_finish_and_stops_the_next() {
        let host = LoopbackHost::new();
        let (entered_tx, entered) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        let gate = MicGate::new();
        let mut chain = MicChain {
            transport: Arc::clone(&host) as Arc<dyn MicTransport>,
            processor: Box::new(HoldFrame {
                entered: entered_tx,
                release: release_rx,
            }),
            encoder: Arc::new(Mutex::new(VoiceEncoder::new().unwrap())),
            epoch: host.epoch,
            capture_latency_us: Arc::new(AtomicU32::new(0)),
            level: Arc::new(AtomicU32::new(f32::NAN.to_bits())),
            level_energy: 0.0,
            level_frames: 0,
            gate: Arc::clone(&gate),
            delivered: Arc::new(AtomicU64::new(0)),
            outbox: Arc::default(),
            stretch: 0,
        };
        let (finished_tx, finished) = mpsc::sync_channel(1);
        let capture = std::thread::spawn(move || {
            chain.frame(&tone(0));
            finished_tx.send(chain).ok();
        });
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("the frame is in progress");
        assert!(
            gate.0.try_lock().is_none(),
            "a frame in progress holds the gate, so close() waits for it"
        );

        let (closed_tx, closed) = mpsc::sync_channel(1);
        let closer_gate = Arc::clone(&gate);
        let closer_host = Arc::clone(&host);
        let closer = std::thread::spawn(move || {
            closer_gate.close();
            closed_tx.send(closer_host.frames().len()).ok();
        });
        release.send(()).unwrap();
        let sent_at_close = closed
            .recv_timeout(Duration::from_secs(10))
            .expect("close() returns");
        assert_eq!(
            sent_at_close, 1,
            "the frame in progress left before close()"
        );

        let mut chain = finished
            .recv_timeout(Duration::from_secs(10))
            .expect("the frame finishes");
        chain.frame(&tone(1));
        assert_eq!(host.frames().len(), 1, "nothing leaves after close()");
        closer.join().unwrap();
        capture.join().unwrap();
    }

    #[test]
    fn remote_desktop_mic_stays_off_for_a_peer_without_mic_uplink() {
        let (mut uplink, host, mic) = uplink(false);
        let now = Instant::now();
        uplink.set_enabled(true);
        uplink.poll(now);
        uplink.flush_states();
        assert!(host.states().is_empty(), "an old host never hears MicState");
        assert_eq!(mic.opens(), 0);
        let state = uplink.state();
        assert!(!state.available);
        assert_eq!(state.reason, Some(MicUnavailable::PeerUnsupported));
        assert!(host.frames().is_empty());
    }

    #[test]
    fn remote_desktop_mic_reports_the_host_sink_state() {
        let (mut uplink, _host, mic) = uplink(true);
        uplink.set_enabled(true);
        for (sink, reason) in [
            (MicSinkState::NotInstalled, MicUnavailable::NotInstalled),
            (MicSinkState::NeedsUpdate, MicUnavailable::NeedsUpdate),
            (MicSinkState::Unsupported, MicUnavailable::HostUnsupported),
            (MicSinkState::Failed, MicUnavailable::HostUnsupported),
        ] {
            uplink.on_status(granted(sink));
            assert_eq!(uplink.state().reason, Some(reason));
        }
        assert_eq!(mic.opens(), 0);
    }

    #[test]
    fn remote_desktop_mic_reports_an_unsupported_host_before_a_missing_grant() {
        let (mut uplink, _host, mic) = uplink(true);
        for (sink, reason) in [
            (MicSinkState::Unsupported, MicUnavailable::HostUnsupported),
            (MicSinkState::NotInstalled, MicUnavailable::NotGranted),
            (MicSinkState::Failed, MicUnavailable::NotGranted),
        ] {
            uplink.on_status(MicStatus {
                granted: false,
                sink,
                active_guests: 0,
            });
            assert_eq!(uplink.state().reason, Some(reason));
        }
        assert_eq!(mic.opens(), 0);
    }

    #[test]
    fn remote_desktop_mic_recovers_from_a_device_unplug() {
        let (mut uplink, host, mic, now) = running();
        assert!(mic.push(0, 30, speech));
        let before = host.frames().len();
        assert!(before > 0);
        mic.unplug();
        uplink.poll(now);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
        uplink.settle(now);
        assert!(!mic.is_open());
        uplink.poll(now + DEVICE_RETRY / 2);
        uplink.settle(now);
        assert_eq!(mic.opens(), 1, "no reopen before the retry delay");

        uplink.poll(now + DEVICE_RETRY);
        uplink.settle(now + DEVICE_RETRY);
        assert_eq!(mic.opens(), 2);
        assert_eq!(
            uplink.state().reason,
            Some(MicUnavailable::DeviceError),
            "not live before the new capture delivers"
        );
        assert!(mic.push(30, 10, speech));
        uplink.poll(now + DEVICE_RETRY);
        assert_eq!(uplink.state().reason, None);
        let frames = host.frames();
        let resumed = frames.get(before).expect("frames after the reopen");
        // The encoder outlives the capture stream: no restart from 0, and a new talkspurt.
        assert!(resumed.frame_seq >= 30, "frame_seq {}", resumed.frame_seq);
        assert_eq!(resumed.flags, MIC_FLAG_TALKSPURT_START);
    }

    #[test]
    fn remote_desktop_mic_stops_when_access_is_refused_while_running_or_reopening() {
        // The stream itself is refused.
        let (mut uplink, _host, mic, now) = running();
        mic.refuse();
        uplink.poll(now);
        uplink.settle(now);
        assert_eq!(
            uplink.state().reason,
            Some(MicUnavailable::PermissionDenied)
        );
        assert!(!uplink.enabled());
        assert!(!mic.is_open());
        uplink.poll(now + DEVICE_RETRY * 10);
        assert_eq!(mic.opens(), 1, "a refused stream is not reopened");

        // The device is lost, and the reopen is refused.
        let (mut uplink, _host, mic, now) = running();
        mic.unplug();
        mic.0.deny_permission.store(true, Ordering::SeqCst);
        uplink.poll(now);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
        uplink.poll(now + DEVICE_RETRY);
        uplink.settle(now + DEVICE_RETRY);
        assert_eq!(
            uplink.state().reason,
            Some(MicUnavailable::PermissionDenied)
        );
        assert!(!uplink.enabled());
        uplink.poll(now + DEVICE_RETRY * 10);
        assert_eq!(mic.opens(), 2, "a refused reopen is not retried");
    }

    /// Polls like the session loop does, from `from` until `until`, calling `each` before every
    /// poll, and returns `until`.
    fn watch(
        uplink: &mut RdMicUplink,
        from: Instant,
        until: Instant,
        mut each: impl FnMut(),
    ) -> Instant {
        let mut at = from;
        while at < until {
            at = (at + STALL_WATCH_GAP / 2).min(until);
            each();
            uplink.poll(at);
            uplink.settle(at);
        }
        until
    }

    #[test]
    fn remote_desktop_mic_reopens_a_capture_that_stops_delivering() {
        let (mut uplink, host, mic, start) = running();
        assert!(mic.push(0, 30, speech));
        uplink.poll(start);
        let before = host.frames().len();

        // The audio server goes away: a stream error that ends nothing, then no more frames.
        mic.stream_error();
        let almost = start + CAPTURE_STALL - Duration::from_millis(1);
        watch(&mut uplink, start, almost, || {});
        assert_eq!(uplink.state().reason, None);
        let lost = watch(&mut uplink, almost, start + CAPTURE_STALL, || {});
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
        assert!(!mic.is_open());

        let now = watch(&mut uplink, lost, lost + DEVICE_RETRY, || {});
        assert_eq!(mic.opens(), 2);
        assert!(uplink.state().enabled);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));

        assert!(mic.push(30, 10, speech));
        uplink.poll(now);
        assert_eq!(uplink.state().reason, None);
        assert!(host.frames().len() > before);
    }

    #[test]
    fn remote_desktop_mic_keeps_a_quiet_room_live() {
        let (mut uplink, _host, mic, start) = running();
        mic.stream_error();
        let mut frame = 0;
        watch(&mut uplink, start, start + CAPTURE_STALL * 4, || {
            assert!(mic.push(frame, 1, |_| [0.0; MIC_FRAME_SAMPLES]));
            frame += 1;
        });
        assert_eq!(uplink.state().reason, None);
        assert_eq!(mic.opens(), 1);
    }

    /// A host that plays what arrives through the real jitter buffer and reports once a second.
    struct PlayingHost {
        decoder: VoiceDecoder,
        /// Packets on their way: (arrival tick, arrival time in us, frame).
        on_the_way: Vec<(u64, u64, MicFrame)>,
        tick: u64,
        start: Instant,
    }

    impl PlayingHost {
        fn new(start: Instant) -> Self {
            Self {
                decoder: VoiceDecoder::new().unwrap(),
                on_the_way: Vec::new(),
                tick: 0,
                start,
            }
        }

        fn now(&self) -> Instant {
            self.start + Duration::from_millis(self.tick * 10)
        }

        /// Captures `ticks` frames of `signal`, one every 10 ms; `arrives` decides about each
        /// frame. Calls `each` with the shown state after every poll of the uplink.
        fn run(
            &mut self,
            (uplink, host, mic): (&mut RdMicUplink, &LoopbackHost, &FakeMic),
            ticks: u64,
            signal: fn(usize) -> [f32; MIC_FRAME_SAMPLES],
            mut arrives: impl FnMut(&MicFrame) -> bool,
            mut each: impl FnMut(bool),
        ) {
            for _ in 0..ticks {
                assert!(mic.push(self.tick as usize, 1, signal));
                for frame in std::mem::take(&mut *host.frames.lock()) {
                    if arrives(&frame) {
                        // 0 to 17 ms of jitter.
                        let late = u64::from(frame.frame_seq).wrapping_mul(7_919) % 18_000;
                        let at = self.tick * 10_000 + late;
                        self.on_the_way.push((at.div_ceil(10_000), at, frame));
                    }
                }
                let tick = self.tick;
                for (_, at, frame) in self.on_the_way.extract_if(.., |(due, ..)| *due <= tick) {
                    self.decoder.push(
                        frame.frame_seq,
                        frame.flags,
                        frame.capture_us.max(1),
                        frame.opus,
                        at,
                    );
                }
                self.decoder.pull_10ms();
                self.tick += 1;
                if self.tick.is_multiple_of(100) {
                    let stats = self.decoder.stats();
                    uplink.on_stats(
                        &MicStats {
                            last_frame_seq: stats.last_frame_seq,
                            last_capture_us: stats.last_capture_us,
                            host_playout_us: 0,
                            loss_permille: 0,
                            fec_frames: 0,
                            plc_frames: 0,
                            buffered_ms: 0,
                        },
                        None,
                    );
                }
                if self.tick.is_multiple_of(5) {
                    uplink.poll(self.now());
                    each(uplink.state().reaching_host);
                }
            }
        }
    }

    fn silence(_: usize) -> [f32; MIC_FRAME_SAMPLES] {
        [0.0; MIC_FRAME_SAMPLES]
    }

    #[test]
    fn remote_desktop_mic_stays_live_through_a_long_silence() {
        let (mut uplink, host, mic, start) = running();
        let mut there = PlayingHost::new(start);
        // The last packet of the speech gets lost.
        let arrives = |frame: &MicFrame| frame.frame_seq != 299;
        there.run((&mut uplink, &host, &mic), 300, speech, arrives, |_| {});
        assert!(uplink.state().reaching_host);

        let mut packets = 0;
        let live = |live: bool| assert!(live, "the mark went although the link works");
        there.run(
            (&mut uplink, &host, &mic),
            1500,
            silence,
            |_| {
                packets += 1;
                true
            },
            live,
        );
        assert!(packets > 25, "silence still sends packets, not {packets}");
        there.run((&mut uplink, &host, &mic), 300, speech, |_| true, live);
    }

    #[test]
    fn remote_desktop_mic_is_live_only_while_the_host_confirms_speech() {
        let (mut uplink, host, mic, start) = running();
        let mut there = PlayingHost::new(start);
        let unconfirmed = |live: bool| assert!(!live, "nothing arrived");
        let nothing = |_: &MicFrame| false;
        there.run(
            (&mut uplink, &host, &mic),
            200,
            speech,
            nothing,
            unconfirmed,
        );
        there.run((&mut uplink, &host, &mic), 300, speech, |_| true, |_| {});
        assert!(uplink.state().reaching_host);

        there.run((&mut uplink, &host, &mic), 600, speech, nothing, |_| {});
        assert!(!uplink.state().reaching_host, "six seconds went missing");
        assert_eq!(uplink.state().reason, None, "the microphone itself works");
        there.run((&mut uplink, &host, &mic), 300, speech, |_| true, |_| {});
        assert!(uplink.state().reaching_host, "the audio arrives again");
    }

    /// Fails every frame, as a broken echo canceller would.
    struct RejectAll;

    impl NearEndProcessor for RejectAll {
        fn clean(
            &mut self,
            _frame: &mut [f32; MIC_FRAME_SAMPLES],
            _capture_latency: Option<Duration>,
        ) -> Result<(), AudioError> {
            Err(AudioError::Device("echo canceller failed".to_owned()))
        }
    }

    #[test]
    fn remote_desktop_mic_is_not_live_while_every_frame_fails_before_it_is_sent() {
        let host = LoopbackHost::new();
        let start = Instant::now();
        let mut delivery = Delivery::new(start);
        delivery.received = 1;
        delivery.poll(start);
        assert!(delivery.confirmed);
        let mut chain = MicChain {
            transport: Arc::clone(&host) as Arc<dyn MicTransport>,
            processor: Box::new(RejectAll),
            encoder: Arc::new(Mutex::new(VoiceEncoder::new().unwrap())),
            epoch: host.epoch,
            capture_latency_us: Arc::new(AtomicU32::new(0)),
            level: Arc::new(AtomicU32::new(f32::NAN.to_bits())),
            level_energy: 0.0,
            level_frames: 0,
            gate: MicGate::new(),
            delivered: Arc::new(AtomicU64::new(0)),
            outbox: Arc::clone(&delivery.outbox),
            stretch: 0,
        };
        for tick in 1..=600 {
            chain.frame(&tone(tick));
            delivery.poll(start + Duration::from_millis(tick as u64 * 10));
        }
        assert!(host.frames().is_empty());
        assert!(!delivery.confirmed);
    }

    #[test]
    fn remote_desktop_mic_does_not_count_a_sleep_as_a_stall() {
        let (mut uplink, _host, mic, start) = running();
        assert!(mic.push(0, 1, speech));
        uplink.poll(start);

        // Windows' monotonic clock runs through a system sleep.
        let woke = start + Duration::from_secs(3600);
        uplink.poll(woke);
        assert_eq!(uplink.state().reason, None);
        let mut frame = 1;
        let now = watch(&mut uplink, woke, woke + CAPTURE_STALL * 2, || {
            assert!(mic.push(frame, 1, speech));
            frame += 1;
        });
        assert_eq!(mic.opens(), 1, "a capture that survived the sleep stays");

        // One that did not survive it is still noticed once it is watched again.
        let again = now + Duration::from_secs(3600);
        uplink.poll(again);
        assert_eq!(uplink.state().reason, None);
        watch(&mut uplink, again, again + CAPTURE_STALL, || {});
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
    }

    #[test]
    fn remote_desktop_mic_bounds_the_reopens_of_a_device_that_stays_silent() {
        let (mut uplink, _host, mic, start) = running();
        let lost = watch(&mut uplink, start, start + CAPTURE_STALL, || {});
        let cycle = DEVICE_RETRY + CAPTURE_STALL;
        watch(&mut uplink, lost, lost + cycle * 10, || {});
        assert_eq!(
            mic.opens(),
            11,
            "one reopen per retry delay and stall window"
        );
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
    }

    #[test]
    fn remote_desktop_mic_keeps_an_unplug_that_arrives_while_the_device_opens() {
        let (mut uplink, _host, mic) = uplink(true);
        let now = Instant::now();
        uplink.on_status(granted(MicSinkState::Ready));
        let (started, release) = mic.hold_next_open();
        uplink.set_enabled(true);
        started
            .recv_timeout(Duration::from_secs(10))
            .expect("the stream started");
        mic.unplug();
        release.send(()).expect("the open waits for its release");
        uplink.settle(now);
        uplink.poll(now);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
    }

    #[test]
    fn remote_desktop_mic_permission_denied_waits_for_the_viewer() {
        let (mut uplink, _host, mic) = uplink(true);
        mic.0.deny_permission.store(true, Ordering::SeqCst);
        let now = Instant::now();
        uplink.on_status(granted(MicSinkState::Ready));
        uplink.set_enabled(true);
        uplink.settle(now);
        assert_eq!(
            uplink.state().reason,
            Some(MicUnavailable::PermissionDenied)
        );
        uplink.poll(now + DEVICE_RETRY * 10);
        assert_eq!(
            mic.opens(),
            1,
            "a refused permission is not retried on its own"
        );

        assert!(
            !uplink.enabled(),
            "a refused permission turns the switch off"
        );
        mic.0.deny_permission.store(false, Ordering::SeqCst);
        uplink.poll(now + DEVICE_RETRY * 20);
        assert_eq!(
            mic.opens(),
            1,
            "a later permission grant starts nothing by itself"
        );
        uplink.set_enabled(true);
        uplink.settle(now);
        assert_eq!(mic.opens(), 2);
        assert!(mic.is_open());
        assert!(uplink.state().available);
    }

    #[test]
    fn remote_desktop_mic_meters_input_level_at_20_hz() {
        let (uplink, _host, mic, _) = running();
        assert!(mic.push(0, (LEVEL_FRAMES - 1) as usize, tone));
        assert_eq!(uplink.state().level_db, None);
        assert!(mic.push(LEVEL_FRAMES as usize - 1, 1, tone));
        let level = uplink.state().level_db.expect("a reading after 50 ms");
        assert!((level + 23.0).abs() < 0.5, "level {level} dBFS");
    }

    #[test]
    fn remote_desktop_mic_reports_latency_and_stays_off_after_a_reconnect() {
        let (mut uplink, host, mic, now) = running();
        let stats = MicStats {
            last_frame_seq: 9,
            last_capture_us: 1,
            host_playout_us: 2,
            loss_permille: 50,
            fec_frames: 3,
            plc_frames: 2,
            buffered_ms: 20,
        };
        uplink.on_stats(&stats, Some(35_000));
        assert_eq!(uplink.state().latency_ms, Some(35.0));
        assert_eq!(uplink.state().stats.map(|s| s.fec_frames), Some(3));

        uplink.reset_link(false);
        uplink.settle(now);
        assert!(!mic.is_open(), "no capture while the link is down");
        assert!(!uplink.enabled());
        assert_eq!(uplink.state().reason, Some(MicUnavailable::PeerUnsupported));
        assert_eq!(uplink.state().latency_ms, None);
        assert_eq!(uplink.state().stats, None);
        uplink.reset_link(true);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::NotGranted));

        uplink.on_status(granted(MicSinkState::Ready));
        uplink.settle(now);
        assert_eq!(
            mic.opens(),
            1,
            "a reconnect never turns the microphone back on"
        );
        uplink.flush_states();
        assert_eq!(host.states(), vec![true]);
    }

    /// A link whose first state send stalls until released.
    struct StallingHost {
        epoch: Instant,
        entered: SyncSender<()>,
        release: Mutex<Receiver<()>>,
        states: Mutex<Vec<bool>>,
    }

    impl MicTransport for StallingHost {
        fn send_mic_frame(&self, _frame: &MicFrame) -> Result<(), SessionError> {
            Ok(())
        }

        fn send_mic_state(&self, enabled: bool) -> Result<(), SessionError> {
            let first = {
                let mut states = self.states.lock();
                states.push(enabled);
                states.len() == 1
            };
            if first {
                self.entered.send(()).expect("the test waits for the send");
                // Returns when the test drops the sender.
                let _ = self.release.lock().recv();
            }
            Ok(())
        }

        fn clock_epoch(&self) -> Result<Instant, SessionError> {
            Ok(self.epoch)
        }
    }

    #[test]
    fn remote_desktop_mic_states_queued_before_a_reconnect_are_not_sent_after_it() {
        let (entered, sending) = mpsc::sync_channel(1);
        let (release, stalled) = mpsc::sync_channel(1);
        let host = Arc::new(StallingHost {
            epoch: Instant::now(),
            entered,
            release: Mutex::new(stalled),
            states: Mutex::new(Vec::new()),
        });
        let mut uplink = RdMicUplink::new(
            Arc::clone(&host) as Arc<dyn MicTransport>,
            Arc::new(FakeMic::default()),
            AudioQueue::default(),
            true,
        )
        .unwrap();
        uplink.on_status(granted(MicSinkState::Ready));
        uplink.set_enabled(true);
        sending
            .recv_timeout(Duration::from_secs(10))
            .expect("the first state is being sent");
        uplink.set_enabled(false);
        uplink.set_enabled(true);

        uplink.reset_link(false);
        uplink.reset_link(true);
        drop(release);
        uplink.flush_states();

        assert_eq!(*host.states.lock(), [true]);
    }

    #[test]
    fn remote_desktop_mic_revoke_turns_the_switch_off_for_good() {
        let (mut uplink, host, mic, now) = running();
        uplink.on_status(MicStatus {
            granted: false,
            sink: MicSinkState::Ready,
            active_guests: 0,
        });
        uplink.settle(now);
        uplink.on_status(granted(MicSinkState::Ready));
        uplink.settle(now);
        assert!(!uplink.enabled());
        assert_eq!(mic.opens(), 1);
        uplink.flush_states();
        assert_eq!(host.states(), vec![true, false]);
    }
}
