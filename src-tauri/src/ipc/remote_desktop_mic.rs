//! Viewer microphone uplink: the local microphone, cleaned by WebRTC AEC3 against exactly what this
//! viewer plays, encoded as 10 ms Opus voice and sent to the host as `MicFrame`s.
//!
//! Capture runs only while the host negotiated `MIC_UPLINK`, its latest `MicStatus` grants the
//! microphone with a ready virtual microphone, and the viewer turned the microphone on. Otherwise
//! no input stream is open. Frames are cleaned, encoded and sent on the capture worker thread, never
//! on the session's receive loop, and the device is opened on its own short-lived thread because the
//! macOS permission prompt blocks the caller until it is answered.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ferryx_rd_app::{ClientSession, SessionError};
use ferryx_rd_proto::{ControlMessage, MicFrame, MicSinkState, MicState, MicStatus};
use ferryx_rd_render::{
    AudioError, AudioInputEvent, AudioQueue, CpalAudioInput, VoiceProcessor, MIC_FRAME_SAMPLES,
};
use ferryx_rd_voice::VoiceEncoder;
use parking_lot::Mutex;
use serde::Serialize;

/// How long a failed or unplugged device waits before the next open attempt.
const DEVICE_RETRY: Duration = Duration::from_secs(1);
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
}

/// What the viewer shows for its microphone.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdMicState {
    pub available: bool,
    pub reason: Option<MicUnavailable>,
    pub enabled: bool,
    /// Input level in dBFS, updated at 20 Hz while the microphone is capturing.
    pub level_db: Option<f32>,
    /// Capture-to-host-playout latency from the host's latest `MicStats`.
    pub latency_ms: Option<f32>,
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

/// The capture thread's pipeline: echo cancellation, level meter, Opus, send.
struct MicChain {
    transport: Arc<dyn MicTransport>,
    processor: VoiceProcessor,
    encoder: Arc<Mutex<VoiceEncoder>>,
    epoch: Instant,
    capture_latency_us: Arc<AtomicU32>,
    level: Arc<AtomicU32>,
    level_energy: f64,
    level_frames: u32,
}

impl MicChain {
    fn frame(&mut self, pcm: &[f32; MIC_FRAME_SAMPLES]) {
        let latency =
            Duration::from_micros(u64::from(self.capture_latency_us.load(Ordering::Relaxed)));
        let captured_at = Instant::now().checked_sub(latency).unwrap_or(self.epoch);
        self.meter(pcm);
        let mut frame = *pcm;
        self.processor
            .set_capture_latency((!latency.is_zero()).then_some(latency));
        if let Err(error) = self.processor.process(&mut frame) {
            // An unprocessed frame could carry the host's own audio back to it.
            tracing::debug!(%error, "microphone frame dropped: voice processing failed");
            return;
        }
        let tick = match self.encoder.lock().encode_10ms(&frame) {
            Ok(tick) => tick,
            Err(error) => {
                tracing::debug!(%error, "microphone frame dropped: Opus encode failed");
                return;
            }
        };
        let Some(opus) = tick.opus else {
            return;
        };
        let frame = MicFrame {
            frame_seq: tick.frame_seq,
            flags: tick.flags,
            capture_us: captured_at
                .saturating_duration_since(self.epoch)
                .as_micros() as u64,
            opus,
        };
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

struct Capture {
    input: Box<dyn MicInput>,
    events: Receiver<AudioInputEvent>,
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
}

impl OpenJob {
    fn run(self) -> Result<Capture, OpenFailure> {
        let processor = VoiceProcessor::new(&self.playback)?;
        let epoch = self.transport.clock_epoch().map_err(|error| OpenFailure {
            reason: MicUnavailable::DeviceError,
            message: error.to_string(),
        })?;
        let mut chain = MicChain {
            transport: self.transport,
            processor,
            encoder: self.encoder,
            epoch,
            capture_latency_us: self.capture_latency_us,
            level: self.level,
            level_energy: 0.0,
            level_frames: 0,
        };
        let (events_tx, events) = mpsc::sync_channel(INPUT_EVENT_CAPACITY);
        let input = self.source.open(
            self.device.as_deref(),
            Box::new(move |pcm: &[f32; MIC_FRAME_SAMPLES]| chain.frame(pcm)),
            events_tx,
        )?;
        Ok(Capture { input, events })
    }
}

/// The microphone of one remote desktop session.
pub struct RdMicUplink {
    transport: Arc<dyn MicTransport>,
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
    failure: Option<MicUnavailable>,
    retry_at: Option<Instant>,
    capture_latency_us: Arc<AtomicU32>,
    /// `f32` dBFS bits; NaN while no reading exists.
    level: Arc<AtomicU32>,
    latency_us: Option<u64>,
}

impl RdMicUplink {
    pub fn new(
        transport: Arc<dyn MicTransport>,
        source: Arc<dyn MicSource>,
        playback: AudioQueue,
        peer_supported: bool,
    ) -> Result<Self, ferryx_rd_voice::Error> {
        Ok(Self {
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
            failure: None,
            retry_at: None,
            capture_latency_us: Arc::new(AtomicU32::new(0)),
            level: Arc::new(AtomicU32::new(f32::NAN.to_bits())),
            latency_us: None,
        })
    }

    /// The viewer's microphone switch. Off at every session start.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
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

    pub fn on_stats(&mut self, latency_us: Option<u64>) {
        self.latency_us = latency_us;
    }

    /// The link to the host dropped (`peer_supported == false` while reconnecting) or came back.
    /// A dropped link forgets the host's grant; a restored one tells the host the viewer's switch
    /// again and waits for its next `MicStatus`, which may already have arrived.
    pub fn reset_link(&mut self, peer_supported: bool) {
        self.peer_supported = peer_supported;
        if !peer_supported {
            self.status = None;
        } else if self.enabled {
            self.send_state();
        }
        self.reconcile(Instant::now());
    }

    /// Collects a finished open, device events and the capture latency, and retries a failed
    /// device. Never blocks.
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
                    self.fail(MicUnavailable::DeviceError, now);
                }
            }
        }
        let mut lost = None;
        if let Some(capture) = &self.capture {
            while let Ok(event) = capture.events.try_recv() {
                match event {
                    AudioInputEvent::Disconnected(message) => lost = Some(message),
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
        }
        if let Some(message) = lost {
            tracing::warn!(%message, "remote desktop microphone disconnected");
            self.close_capture();
            self.fail(MicUnavailable::DeviceError, now);
        }
        self.reconcile(now);
    }

    pub fn state(&self) -> RdMicState {
        let reason = self.reason();
        let level = f32::from_bits(self.level.load(Ordering::Relaxed));
        RdMicState {
            available: reason.is_none(),
            reason,
            enabled: self.enabled,
            level_db: (self.capture.is_some() && !level.is_nan()).then_some(level),
            latency_ms: self
                .latency_us
                .filter(|_| self.capture.is_some())
                .map(|us| us as f32 / 1000.0),
        }
    }

    fn host_reason(&self) -> Option<MicUnavailable> {
        if !self.peer_supported {
            return Some(MicUnavailable::PeerUnsupported);
        }
        let status = match self.status {
            Some(status) if status.granted => status,
            _ => return Some(MicUnavailable::NotGranted),
        };
        match status.sink {
            MicSinkState::Ready => None,
            MicSinkState::NotInstalled => Some(MicUnavailable::NotInstalled),
            MicSinkState::NeedsUpdate => Some(MicUnavailable::NeedsUpdate),
            MicSinkState::Unsupported | MicSinkState::Failed => {
                Some(MicUnavailable::HostUnsupported)
            }
        }
    }

    fn reason(&self) -> Option<MicUnavailable> {
        self.host_reason().or(self.failure)
    }

    fn wanted(&self) -> bool {
        self.enabled && self.host_reason().is_none()
    }

    fn send_state(&self) {
        if !self.peer_supported {
            return;
        }
        if let Err(error) = self.transport.send_mic_state(self.enabled) {
            tracing::debug!(%error, enabled = self.enabled, "microphone state not sent");
        }
    }

    fn reconcile(&mut self, now: Instant) {
        if !self.wanted() {
            self.close_capture();
            return;
        }
        if self.capture.is_some() || self.opening.is_some() {
            return;
        }
        match self.failure {
            // Only the viewer (a new switch or device choice) retries a refused permission.
            Some(MicUnavailable::PermissionDenied) => return,
            Some(_) if self.retry_at.is_some_and(|at| now < at) => return,
            _ => {}
        }
        self.start_open(now);
    }

    fn start_open(&mut self, now: Instant) {
        let job = OpenJob {
            transport: Arc::clone(&self.transport),
            source: Arc::clone(&self.source),
            playback: self.playback.clone(),
            encoder: Arc::clone(&self.encoder),
            device: self.device.clone(),
            capture_latency_us: Arc::clone(&self.capture_latency_us),
            level: Arc::clone(&self.level),
        };
        let (done, opening) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("ferryx-rd-mic-open".to_owned())
            .spawn(move || {
                // The uplink may be gone; a capture nobody receives is dropped here.
                let _ = done.send(job.run());
            });
        match spawned {
            Ok(_) => self.opening = Some(opening),
            Err(error) => {
                tracing::warn!(%error, "remote desktop microphone open thread failed");
                self.fail(MicUnavailable::DeviceError, now);
            }
        }
    }

    fn apply_open(&mut self, result: Result<Capture, OpenFailure>, now: Instant) {
        match result {
            Ok(capture) => {
                self.failure = None;
                self.retry_at = None;
                if self.wanted() {
                    self.capture = Some(capture);
                } else {
                    drop(capture);
                    self.encoder.lock().mark_gap();
                }
            }
            Err(failure) => {
                tracing::warn!(message = %failure.message, "remote desktop microphone unavailable");
                self.fail(failure.reason, now);
            }
        }
    }

    fn fail(&mut self, reason: MicUnavailable, now: Instant) {
        self.failure = Some(reason);
        self.retry_at = Some(now + DEVICE_RETRY);
    }

    fn close_capture(&mut self) {
        if let Some(capture) = self.capture.take() {
            // Dropping the input stops the device and joins the capture thread, so the
            // encoder is free again before the gap is marked.
            drop(capture);
            self.encoder.lock().mark_gap();
        }
        self.capture_latency_us.store(0, Ordering::Relaxed);
        self.level.store(f32::NAN.to_bits(), Ordering::Relaxed);
        self.latency_us = None;
    }

    /// Waits for an open in flight, so tests observe its result without polling.
    #[cfg(test)]
    fn settle(&mut self, now: Instant) {
        if let Some(opening) = self.opening.take() {
            let result = opening
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("microphone open did not finish"));
            self.apply_open(result, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use ferryx_rd_voice::{FrameKind, PushOutcome, VoiceDecoder, MIC_FLAG_TALKSPURT_START};

    /// A loopback host: records every state change and frame the viewer sends.
    struct LoopbackHost {
        epoch: Instant,
        frames: Mutex<Vec<MicFrame>>,
        states: Mutex<Vec<bool>>,
    }

    impl LoopbackHost {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                epoch: Instant::now(),
                frames: Mutex::new(Vec::new()),
                states: Mutex::new(Vec::new()),
            })
        }

        fn frames(&self) -> Vec<MicFrame> {
            self.frames.lock().clone()
        }

        fn states(&self) -> Vec<bool> {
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
    struct FakeMicState {
        sink: Mutex<Option<MicFrameSink>>,
        events: Mutex<Option<SyncSender<AudioInputEvent>>>,
        opens: AtomicUsize,
        deny_permission: std::sync::atomic::AtomicBool,
    }

    /// A microphone driven by the test: frames are delivered synchronously by `push`.
    #[derive(Default, Clone)]
    struct FakeMic(Arc<FakeMicState>);

    struct FakeInput(Arc<FakeMicState>);

    impl Drop for FakeInput {
        fn drop(&mut self) {
            self.0.sink.lock().take();
            self.0.events.lock().take();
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
            self.0.opens.fetch_add(1, Ordering::SeqCst);
            if self.0.deny_permission.load(Ordering::SeqCst) {
                return Err(AudioError::PermissionDenied);
            }
            *self.0.sink.lock() = Some(sink);
            *self.0.events.lock() = Some(events);
            Ok(Box::new(FakeInput(Arc::clone(&self.0))))
        }
    }

    impl FakeMic {
        fn opens(&self) -> usize {
            self.0.opens.load(Ordering::SeqCst)
        }

        fn is_open(&self) -> bool {
            self.0.sink.lock().is_some()
        }

        /// Delivers `count` frames starting at frame index `first`; false when no stream is open.
        fn push(
            &self,
            first: usize,
            count: usize,
            signal: fn(usize) -> [f32; MIC_FRAME_SAMPLES],
        ) -> bool {
            let mut sink = self.0.sink.lock();
            let Some(sink) = sink.as_mut() else {
                return false;
            };
            for index in first..first + count {
                sink(&signal(index));
            }
            true
        }

        fn unplug(&self) {
            let events = self.0.events.lock().clone().expect("stream open");
            events
                .send(AudioInputEvent::Disconnected("device removed".to_owned()))
                .unwrap();
        }
    }

    /// A talker: 140 Hz voice with harmonics at -20 dBFS, four syllables a second.
    fn speech(frame: usize) -> [f32; MIC_FRAME_SAMPLES] {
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

    fn uplink(peer_supported: bool) -> (RdMicUplink, Arc<LoopbackHost>, FakeMic) {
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

    fn granted(sink: MicSinkState) -> MicStatus {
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
        uplink.set_enabled(true);
        uplink.on_status(granted(MicSinkState::Ready));
        uplink.settle(now);
        assert!(mic.is_open());
        (uplink, host, mic, now)
    }

    #[test]
    fn remote_desktop_mic_sends_nothing_before_the_host_grants_it() {
        let (mut uplink, host, mic) = uplink(true);
        let now = Instant::now();
        uplink.set_enabled(true);
        assert_eq!(host.states(), vec![true]);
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
        assert_eq!(host.states(), vec![true, false]);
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

    #[test]
    fn remote_desktop_mic_stays_off_for_a_peer_without_mic_uplink() {
        let (mut uplink, host, mic) = uplink(false);
        let now = Instant::now();
        uplink.set_enabled(true);
        uplink.poll(now);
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
    fn remote_desktop_mic_recovers_from_a_device_unplug() {
        let (mut uplink, host, mic, now) = running();
        assert!(mic.push(0, 30, speech));
        let before = host.frames().len();
        assert!(before > 0);
        mic.unplug();
        uplink.poll(now);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::DeviceError));
        assert!(!mic.is_open());
        uplink.poll(now + DEVICE_RETRY / 2);
        uplink.settle(now);
        assert_eq!(mic.opens(), 1, "no reopen before the retry delay");

        uplink.poll(now + DEVICE_RETRY);
        uplink.settle(now + DEVICE_RETRY);
        assert_eq!(mic.opens(), 2);
        assert_eq!(uplink.state().reason, None);
        assert!(mic.push(30, 10, speech));
        let frames = host.frames();
        let resumed = frames.get(before).expect("frames after the reopen");
        // The encoder outlives the capture stream: no restart from 0, and a new talkspurt.
        assert!(resumed.frame_seq >= 30, "frame_seq {}", resumed.frame_seq);
        assert_eq!(resumed.flags, MIC_FLAG_TALKSPURT_START);
    }

    #[test]
    fn remote_desktop_mic_permission_denied_waits_for_the_viewer() {
        let (mut uplink, _host, mic) = uplink(true);
        mic.0.deny_permission.store(true, Ordering::SeqCst);
        let now = Instant::now();
        uplink.set_enabled(true);
        uplink.on_status(granted(MicSinkState::Ready));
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

        mic.0.deny_permission.store(false, Ordering::SeqCst);
        uplink.set_enabled(false);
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
    fn remote_desktop_mic_reports_latency_and_reasserts_after_a_reconnect() {
        let (mut uplink, host, mic, now) = running();
        uplink.on_stats(Some(35_000));
        assert_eq!(uplink.state().latency_ms, Some(35.0));

        uplink.reset_link(false);
        assert!(!mic.is_open(), "no capture while the link is down");
        assert_eq!(uplink.state().reason, Some(MicUnavailable::PeerUnsupported));
        assert_eq!(uplink.state().latency_ms, None);
        uplink.reset_link(true);
        assert_eq!(uplink.state().reason, Some(MicUnavailable::NotGranted));
        assert!(!mic.is_open(), "no capture until the host grants it again");
        assert_eq!(host.states(), vec![true, true]);

        uplink.on_status(granted(MicSinkState::Ready));
        uplink.settle(now);
        assert_eq!(mic.opens(), 2);
        assert!(mic.is_open());
    }
}
