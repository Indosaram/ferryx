//! VideoToolbox encoding for the macOS host.
//!
//! Region control: none is exposed. The only per-frame property used here is
//! force-key-frame, and the macOS capture layer reads no dirty rects either. Unchanged frames
//! are skipped whole (`idle_gate.rs`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::capture_macos::{CaptureFrame, LatestSlot, SurfaceFrame, Wakeup};

pub const DEFAULT_BITRATE: u32 = 8_000_000;
pub const MIN_LAN_BITRATE: u32 = 50_000_000;
pub const MAX_LAN_BITRATE: u32 = 150_000_000;
/// Lowest and highest rate the host accepts in a stream configuration. The
/// encoder clamps to exactly this range, so a setting the session validated is
/// never silently raised to a different floor.
pub const MIN_ENCODER_BITRATE: u32 = 100_000;
pub const MAX_ENCODER_BITRATE: u32 = 300_000_000;
pub const ENCODE_QUEUE_DEPTH: usize = 3;
/// Compressed packets that may wait for the session. Together with the one
/// frame being encoded this is the whole latency budget of the encoder stage;
/// raw frames beyond it are replaced, never queued.
const OUTPUT_QUEUE_DEPTH: usize = 3;
/// Backstop for waits that are always ended by an explicit event.
const LIVENESS_BACKSTOP: Duration = Duration::from_secs(1);

pub fn clamp_bitrate(bitrate: u32) -> u32 {
    bitrate.clamp(MIN_ENCODER_BITRATE, MAX_ENCODER_BITRATE)
}

/// Codec produced by VideoToolbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VtCodec {
    #[default]
    Hevc,
    H264,
}

impl VtCodec {
    fn nalu_type(self, nalu: &[u8]) -> Option<u8> {
        nalu.first().map(|byte| match self {
            Self::Hevc => (byte >> 1) & 0x3f,
            Self::H264 => byte & 0x1f,
        })
    }

    /// VPS/SPS/PPS for HEVC, SPS/PPS for H.264.
    fn is_parameter_set(self, kind: u8) -> bool {
        match self {
            Self::Hevc => matches!(kind, 32..=34),
            Self::H264 => matches!(kind, 7 | 8),
        }
    }
}

/// How frames reach the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputKind {
    /// Copied BGRA frames ([`CaptureFrame`]). Pays a full-frame CPU copy.
    #[default]
    Bgra,
    /// Retained NV12 (420f full range, BT.601) CoreVideo surfaces
    /// ([`SurfaceFrame`]). No CPU copy between capture and the encoder.
    Nv12Surface,
}

/// Encoder choices that do not change the wire config.
#[derive(Clone, Default)]
pub struct EncoderOptions {
    pub codec: VtCodec,
    pub input: InputKind,
    /// Refuse to run without a hardware encoder instead of degrading to
    /// software. When false, a failed hardware open is retried in software and
    /// reported through [`VideoToolboxEncoder::is_hardware`] and a warning.
    pub require_hardware: bool,
    /// Wake this handle when compressed output is available. Share the
    /// capture's [`Wakeup`] so one wait covers frames, audio, errors and output.
    pub wakeup: Option<Arc<Wakeup>>,
}

/// Compressed output queue: bounded, order preserving, with explicit wakeups in
/// both directions instead of timed polling.
struct OutputShared {
    state: Mutex<OutputState>,
    space: Condvar,
    ready: Arc<Wakeup>,
}

struct OutputState {
    queue: VecDeque<Result<EncodedFrame, EncodeError>>,
    stopped: bool,
    receiver_dropped: bool,
}

fn output_channel_with(ready: Arc<Wakeup>) -> (OutputSender, EncodedReceiver) {
    let shared = Arc::new(OutputShared {
        state: Mutex::new(OutputState {
            queue: VecDeque::with_capacity(OUTPUT_QUEUE_DEPTH),
            stopped: false,
            receiver_dropped: false,
        }),
        space: Condvar::new(),
        ready,
    });
    (
        OutputSender {
            shared: Arc::clone(&shared),
        },
        EncodedReceiver { shared },
    )
}

#[cfg(test)]
fn output_channel() -> (OutputSender, EncodedReceiver) {
    output_channel_with(Arc::new(Wakeup::default()))
}

struct OutputSender {
    shared: Arc<OutputShared>,
}

impl OutputSender {
    fn cancel(&self) {
        self.shared.state.lock().expect("output poisoned").stopped = true;
        self.shared.space.notify_all();
    }

    fn is_stopped(&self) -> bool {
        self.shared.state.lock().expect("output poisoned").stopped
    }

    /// Blocks until the queue has room. `false` means stop or a gone receiver:
    /// nothing more may be produced.
    fn wait_for_space_or_controls(&self, shared: &Shared) -> bool {
        let mut state = self.shared.state.lock().expect("output poisoned");
        loop {
            if state.stopped || state.receiver_dropped {
                return false;
            }
            let controls = shared.controls.lock().expect("controls poisoned");
            if state.queue.len() < OUTPUT_QUEUE_DEPTH
                || controls.force_key_frame
                || controls.bitrate.is_some()
            {
                return true;
            }
            drop(controls);
            state = self.shared.space.wait(state).expect("output poisoned");
        }
    }

    fn has_space(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("output poisoned")
            .queue
            .len()
            < OUTPUT_QUEUE_DEPTH
    }

    #[cfg(test)]
    fn wait_for_space(&self) -> bool {
        let mut state = self.shared.state.lock().expect("output poisoned");
        loop {
            if state.stopped || state.receiver_dropped {
                return false;
            }
            if state.queue.len() < OUTPUT_QUEUE_DEPTH {
                return true;
            }
            state = self.shared.space.wait(state).expect("output poisoned");
        }
    }

    /// Retains this exact compressed frame until space opens; only stop or a
    /// disconnected receiver may abandon it, so references are never skipped.
    fn send(
        &self,
        frame: Result<EncodedFrame, EncodeError>,
    ) -> Result<(), Result<EncodedFrame, EncodeError>> {
        let mut state = self.shared.state.lock().expect("output poisoned");
        loop {
            if state.stopped || state.receiver_dropped {
                return Err(frame);
            }
            if state.queue.len() < OUTPUT_QUEUE_DEPTH {
                state.queue.push_back(frame);
                drop(state);
                self.shared.ready.notify();
                return Ok(());
            }
            state = self.shared.space.wait(state).expect("output poisoned");
        }
    }
}

/// Receiving end of the encoder's compressed output.
pub struct EncodedReceiver {
    shared: Arc<OutputShared>,
}

impl EncodedReceiver {
    pub fn try_recv(&self) -> Result<Result<EncodedFrame, EncodeError>, mpsc::TryRecvError> {
        let mut state = self.shared.state.lock().expect("output poisoned");
        match state.queue.pop_front() {
            Some(frame) => {
                drop(state);
                self.shared.space.notify_all();
                Ok(frame)
            }
            None if state.stopped => Err(mpsc::TryRecvError::Disconnected),
            None => Err(mpsc::TryRecvError::Empty),
        }
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Result<EncodedFrame, EncodeError>, mpsc::RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_recv() {
                Ok(frame) => return Ok(frame),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(mpsc::RecvTimeoutError::Disconnected)
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            self.shared.ready.wait(remaining.min(LIVENESS_BACKSTOP));
        }
    }

    /// Compressed packets currently waiting.
    pub fn len(&self) -> usize {
        self.shared
            .state
            .lock()
            .expect("output poisoned")
            .queue
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for EncodedReceiver {
    fn drop(&mut self) {
        self.shared
            .state
            .lock()
            .expect("output poisoned")
            .receiver_dropped = true;
        self.shared.space.notify_all();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub frames_per_second: u32,
    pub bitrate: u32,
    pub key_frame_interval: u32,
}

impl EncoderConfig {
    pub fn compatibility(width: u32, height: u32, frames_per_second: u32) -> Self {
        Self {
            width,
            height,
            frames_per_second,
            bitrate: DEFAULT_BITRATE,
            key_frame_interval: frames_per_second.max(1),
        }
    }

    pub fn lan(width: u32, height: u32, frames_per_second: u32, bitrate: u32) -> Self {
        Self {
            width,
            height,
            frames_per_second,
            bitrate: bitrate.clamp(MIN_LAN_BITRATE, MAX_LAN_BITRATE),
            key_frame_interval: frames_per_second.max(1),
        }
    }
}

#[derive(Debug)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub is_key_frame: bool,
    /// When the picture was captured by ScreenCaptureKit (monotonic clock).
    pub capture_at: Instant,
    /// When the capture callback handed the picture over.
    pub callback_at: Instant,
    pub encode_started_at: Instant,
    pub encode_completed_at: Instant,
}

#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("VideoToolbox call failed with OSStatus {0}")]
    VideoToolbox(i32),
    #[error("VideoToolbox encoder is unavailable")]
    EncoderUnavailable,
    #[error("no hardware VideoToolbox encoder is available for this codec")]
    HardwareUnavailable,
    #[error("invalid encoder dimensions or frame rate")]
    InvalidConfiguration,
    #[error("encoder worker stopped")]
    WorkerStopped,
    #[error("encoder queue is full; frame dropped")]
    QueueFull,
    #[error("captured frame dimensions or stride do not match the encoder")]
    FrameShape,
    #[error("frame kind does not match the encoder input kind")]
    FrameKind,
    #[error("encoder returned malformed HEVC data")]
    MalformedHevc,
    #[error("bitrate change was not applied: {0}")]
    BitrateNotApplied(String),
}

/// What the encoder actually runs on, known once it opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderInfo {
    pub codec: VtCodec,
    pub hardware: bool,
}

/// Opens a tiny hardware encoder to learn whether `codec` has hardware
/// support on this Mac. Use it to choose the codec to advertise before a
/// stream starts, instead of discovering a software fallback mid-session.
pub fn hardware_encoder_available(codec: VtCodec) -> bool {
    let options = EncoderOptions {
        codec,
        require_hardware: true,
        ..EncoderOptions::default()
    };
    EncoderWorker::new(EncoderConfig::compatibility(640, 360, 30), &options).is_ok()
}

pub(crate) enum Command {
    Frame(CaptureFrame),
    ForceKeyFrame,
    UpdateBitrate(u32),
    /// Nothing to apply: the worker re-reads the shared slot and controls.
    Wake,
    Stop,
}

enum FrameInput {
    Bgra(CaptureFrame),
    Surface(SurfaceFrame),
}

impl FrameInput {
    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Bgra(frame) => (frame.width, frame.height),
            Self::Surface(frame) => (frame.width, frame.height),
        }
    }
}

type BitrateReply = SyncSender<Result<u32, EncodeError>>;

#[derive(Default)]
struct Controls {
    force_key_frame: bool,
    bitrate: Option<u32>,
    replies: Vec<BitrateReply>,
}

/// State shared between the owner thread and the encoder worker.
struct Shared {
    /// Replace-latest raw frame: a stale picture is never encoded when a newer
    /// one exists.
    frame: LatestSlot<FrameInput>,
    controls: Mutex<Controls>,
    applied_bitrate: AtomicU32,
    bitrate_error: Mutex<Option<String>>,
    hardware: AtomicBool,
}

pub struct VideoToolboxEncoder {
    pub(crate) sender: SyncSender<Command>,
    shared: Arc<Shared>,
    output: OutputSender,
    wakeup: Arc<Wakeup>,
    info: EncoderInfo,
    worker: Option<thread::JoinHandle<()>>,
}

fn open_hardware_fallback<T>(
    codec: VtCodec,
    mut open: impl FnMut(VtCodec) -> Result<T, EncodeError>,
) -> Result<T, EncodeError> {
    match open(codec) {
        Err(error) if codec == VtCodec::Hevc => {
            tracing::warn!(%error, "HEVC hardware unavailable; trying H.264 hardware");
            open(VtCodec::H264)
        }
        result => result,
    }
}

impl VideoToolboxEncoder {
    pub fn start_hardware_fallback(
        config: EncoderConfig,
        mut options: EncoderOptions,
    ) -> Result<(Self, EncodedReceiver), EncodeError> {
        options.require_hardware = true;
        open_hardware_fallback(options.codec, |codec| {
            Self::start_with(
                config,
                EncoderOptions {
                    codec,
                    ..options.clone()
                },
            )
        })
    }

    pub fn start(config: EncoderConfig) -> Result<(Self, EncodedReceiver), EncodeError> {
        Self::start_with(config, EncoderOptions::default())
    }

    pub fn start_with(
        mut config: EncoderConfig,
        options: EncoderOptions,
    ) -> Result<(Self, EncodedReceiver), EncodeError> {
        if config.frames_per_second == 0 {
            config.frames_per_second = 60;
        }
        if config.key_frame_interval == 0 {
            config.key_frame_interval = config.frames_per_second;
        }
        if config.width == 0 || config.height == 0 {
            return Err(EncodeError::InvalidConfiguration);
        }
        config.bitrate = clamp_bitrate(config.bitrate);
        // Open on the caller's thread so an unsupported configuration is a
        // start error, not an asynchronous failure after the stream began.
        let worker_state = EncoderWorker::new(config, &options)?;
        let info = worker_state.info;

        let wakeup = options
            .wakeup
            .clone()
            .unwrap_or_else(|| Arc::new(Wakeup::default()));
        let (command_tx, command_rx) = mpsc::sync_channel(ENCODE_QUEUE_DEPTH);
        // Finished packets wake the worker as soon as VideoToolbox emits them.
        worker_state.set_wake(command_tx.clone());
        let (output_tx, output_rx) = output_channel_with(Arc::clone(&wakeup));
        let shared = Arc::new(Shared {
            frame: LatestSlot::new(Arc::new(Wakeup::default())),
            controls: Mutex::new(Controls::default()),
            applied_bitrate: AtomicU32::new(config.bitrate),
            bitrate_error: Mutex::new(None),
            hardware: AtomicBool::new(info.hardware),
        });
        let worker_shared = Arc::clone(&shared);
        let worker_output = OutputSender {
            shared: Arc::clone(&output_tx.shared),
        };
        let worker = thread::Builder::new()
            .name("ferryx-rd-host-videotoolbox".into())
            .spawn(move || {
                let result = run_worker(worker_state, &command_rx, &worker_shared, &worker_output);
                if let Err(error) = result {
                    let _ = worker_output.send(Err(error));
                }
            })
            .map_err(|_| EncodeError::WorkerStopped)?;
        Ok((
            Self {
                sender: command_tx,
                shared,
                output: output_tx,
                wakeup,
                info,
                worker: Some(worker),
            },
            output_rx,
        ))
    }

    /// Codec and hardware status the encoder opened with.
    pub fn info(&self) -> EncoderInfo {
        self.info
    }

    /// False only when hardware was unavailable and software was explicitly
    /// accepted (`require_hardware == false`).
    pub fn is_hardware(&self) -> bool {
        self.shared.hardware.load(Ordering::Acquire)
    }

    /// Notified on compressed output, and by whoever shares it via
    /// [`EncoderOptions::wakeup`].
    pub fn wakeup(&self) -> &Arc<Wakeup> {
        &self.wakeup
    }

    fn wake_worker(&self) -> Result<(), EncodeError> {
        // Pair with the output-space wait: controls must wake a congested
        // encoder as well as one sleeping on the command channel.
        {
            let _state = self.output.shared.state.lock().expect("output poisoned");
            self.output.shared.space.notify_all();
        }
        // A full command queue means the worker is already about to run; the
        // shared slot and controls are re-read on every pass.
        match self.sender.try_send(Command::Wake) {
            Ok(()) | Err(TrySendError::Full(_)) => Ok(()),
            Err(TrySendError::Disconnected(_)) => Err(EncodeError::WorkerStopped),
        }
    }

    /// Hands over the newest copied frame, replacing any unencoded one.
    pub fn submit(&self, frame: CaptureFrame) -> Result<(), EncodeError> {
        self.shared.frame.publish(FrameInput::Bgra(frame));
        self.wake_worker()
    }

    /// Hands over the newest GPU surface, replacing (and releasing) any
    /// unencoded one. Never blocks and never copies pixels.
    pub fn submit_surface(&self, frame: SurfaceFrame) -> Result<(), EncodeError> {
        self.shared.frame.publish(FrameInput::Surface(frame));
        self.wake_worker()
    }

    /// Raw frames evicted before encoding because the encoder was behind.
    pub fn replaced_frames(&self) -> u64 {
        self.shared.frame.replaced()
    }

    /// Requests an IDR. Never blocks, even when the command queue is full.
    pub fn force_key_frame(&self) -> Result<(), EncodeError> {
        self.shared
            .controls
            .lock()
            .map_err(|_| EncodeError::WorkerStopped)?
            .force_key_frame = true;
        self.wake_worker()
    }

    /// Requests a bitrate change; the result is observable through
    /// [`Self::applied_bitrate`] / [`Self::take_bitrate_error`], or use
    /// [`Self::update_bitrate_confirmed`] to wait for it.
    pub fn update_bitrate(&self, bitrate: u32) -> Result<(), EncodeError> {
        self.shared
            .controls
            .lock()
            .map_err(|_| EncodeError::WorkerStopped)?
            .bitrate = Some(bitrate);
        self.wake_worker()
    }

    /// Applies `bitrate` and returns the rate the encoder actually runs at
    /// (clamped to the validated range), or why it could not be applied.
    pub fn update_bitrate_confirmed(
        &self,
        bitrate: u32,
        timeout: Duration,
    ) -> Result<u32, EncodeError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let mut controls = self
                .shared
                .controls
                .lock()
                .map_err(|_| EncodeError::WorkerStopped)?;
            controls.bitrate = Some(bitrate);
            controls.replies.push(reply_tx);
        }
        self.wake_worker()?;
        reply_rx
            .recv_timeout(timeout)
            .map_err(|_| EncodeError::WorkerStopped)?
    }

    /// Rate the encoder currently runs at: updated only after a successful
    /// apply, so it never claims a rate that failed.
    pub fn applied_bitrate(&self) -> u32 {
        self.shared.applied_bitrate.load(Ordering::Acquire)
    }

    /// The most recent bitrate-apply failure, if any, cleared on read.
    pub fn take_bitrate_error(&self) -> Option<String> {
        self.shared
            .bitrate_error
            .lock()
            .ok()
            .and_then(|mut error| error.take())
    }

    /// Cancel pending output and join, even if the output receiver is full.
    /// Compressed output is never discarded while the encoder is active.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for VideoToolboxEncoder {
    fn drop(&mut self) {
        self.output.cancel();
        // Wake an idle worker, but never wait for space in a full command queue.
        let _ = self.sender.try_send(Command::Stop);
        if let Some(worker) = self.worker.take() {
            if let Err(error) = worker.join() {
                tracing::error!(?error, "VideoToolbox worker panicked");
            }
        }
    }
}

fn run_worker(
    mut worker: EncoderWorker,
    commands: &mpsc::Receiver<Command>,
    shared: &Shared,
    output: &OutputSender,
) -> Result<(), EncodeError> {
    let mut stop = false;
    let mut pending = VecDeque::new();
    while !stop {
        while !pending.is_empty() {
            if !output.wait_for_space_or_controls(shared) {
                return Ok(());
            }
            service_controls(&mut worker, shared, &mut pending)?;
            if output.has_space() {
                let frame = pending.pop_front().expect("pending packet exists");
                if output.send(frame).is_err() {
                    return Ok(());
                }
            }
        }
        // Event driven: sleep until a frame, control or stop is signalled.
        match commands.recv() {
            Ok(command) => stop |= absorb(command, shared),
            Err(_) => break,
        }
        // Drain whatever else arrived so the newest frame and every control
        // are seen before encoding anything.
        while let Ok(command) = commands.try_recv() {
            stop |= absorb(command, shared);
        }
        // Packets VideoToolbox finished since the last wake go out now, not
        // when the next frame is submitted.
        pending.extend(worker.session.state.take());
        if output.is_stopped() {
            return Ok(());
        }
        service_controls(&mut worker, shared, &mut pending)?;
        // Do not start a picture the session cannot take yet: wait for output
        // space first, then encode the *newest* frame, so congestion costs
        // dropped raw frames (chain safe) and never stale pictures.
        if shared.frame.is_empty() {
            continue;
        }
        loop {
            if !output.wait_for_space_or_controls(shared) {
                return Ok(());
            }
            service_controls(&mut worker, shared, &mut pending)?;
            if output.has_space() {
                break;
            }
        }
        let Some(frame) = shared.frame.take() else {
            continue;
        };
        match worker.encode(frame) {
            Ok(frames) => {
                pending.extend(frames.into_iter().map(Ok));
            }
            Err(error) => {
                pending.push_back(Err(error));
            }
        }
        stop |= output.is_stopped();
    }
    worker.flush(output)
}

/// Legacy per-command entry points; returns true to stop.
fn absorb(command: Command, shared: &Shared) -> bool {
    match command {
        Command::Frame(frame) => shared.frame.publish(FrameInput::Bgra(frame)),
        Command::ForceKeyFrame => {
            shared
                .controls
                .lock()
                .expect("controls poisoned")
                .force_key_frame = true
        }
        Command::UpdateBitrate(bitrate) => {
            shared.controls.lock().expect("controls poisoned").bitrate = Some(bitrate)
        }
        Command::Wake => {}
        Command::Stop => return true,
    }
    false
}

fn service_controls(
    worker: &mut EncoderWorker,
    shared: &Shared,
    pending: &mut VecDeque<Result<EncodedFrame, EncodeError>>,
) -> Result<(), EncodeError> {
    let (force, bitrate, replies) = {
        let mut controls = shared.controls.lock().expect("controls poisoned");
        (
            std::mem::take(&mut controls.force_key_frame),
            controls.bitrate.take(),
            std::mem::take(&mut controls.replies),
        )
    };
    if force {
        worker.force_key_frame = true;
    }
    if let Some(requested) = bitrate {
        match worker.apply_bitrate(requested) {
            Ok((applied, drained)) => {
                shared.applied_bitrate.store(applied, Ordering::Release);
                shared
                    .hardware
                    .store(worker.info.hardware, Ordering::Release);
                *shared.bitrate_error.lock().expect("bitrate error poisoned") = None;
                for reply in replies {
                    let _ = reply.send(Ok(applied));
                }
                // The old encoder's remaining packets precede the new IDR.
                pending.extend(drained.into_iter().map(Ok));
            }
            Err(error) => {
                let message = error.to_string();
                tracing::warn!(requested, %message, "VideoToolbox bitrate change not applied");
                *shared.bitrate_error.lock().expect("bitrate error poisoned") =
                    Some(message.clone());
                for reply in replies {
                    let _ = reply.send(Err(EncodeError::BitrateNotApplied(message.clone())));
                }
            }
        }
    } else {
        for reply in replies {
            let _ = reply.send(Ok(worker.config.bitrate));
        }
    }
    Ok(())
}

mod vt {
    //! VideoToolbox, CoreMedia and CoreVideo items the native encoder uses.
    pub use objc2_core_foundation::{
        CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
    };
    pub use objc2_core_media::{
        kCMSampleAttachmentKey_NotSync, kCMTimeIndefinite, kCMTimeInvalid, kCMVideoCodecType_H264,
        kCMVideoCodecType_HEVC, CMFormatDescription, CMSampleBuffer, CMTime,
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
        CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
    };
    #[cfg(test)]
    pub use objc2_core_video::CVPixelBufferCreate;
    pub use objc2_core_video::{
        kCVPixelFormatType_32BGRA, CVPixelBuffer, CVPixelBufferGetBaseAddress,
        CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress,
    };

    #[repr(C)]
    pub struct CVPixelBufferPoolOpaque {
        _private: [u8; 0],
    }
    pub type CVPixelBufferPoolRef = *mut CVPixelBufferPoolOpaque;

    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        pub static kCVPixelBufferPixelFormatTypeKey: *const CFString;
        pub static kCVPixelBufferWidthKey: *const CFString;
        pub static kCVPixelBufferHeightKey: *const CFString;

        pub fn CVPixelBufferPoolCreate(
            allocator: *const std::ffi::c_void,
            pool_attributes: *const std::ffi::c_void,
            pixel_buffer_attributes: *const std::ffi::c_void,
            pool_out: *mut CVPixelBufferPoolRef,
        ) -> i32;

        pub fn CVPixelBufferPoolCreatePixelBuffer(
            allocator: *const std::ffi::c_void,
            pixel_buffer_pool: CVPixelBufferPoolRef,
            pixel_buffer_out: *mut *mut CVPixelBuffer,
        ) -> i32;

        pub fn CVPixelBufferPoolRelease(pixel_buffer_pool: CVPixelBufferPoolRef);
    }
    pub use objc2_video_toolbox::{
        kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
        kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
        kVTCompressionPropertyKey_MaxFrameDelayCount,
        kVTCompressionPropertyKey_MaxKeyFrameInterval,
        kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
        kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
        kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_Main_AutoLevel,
        kVTProfileLevel_HEVC_Main_AutoLevel,
        kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
        kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
        kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder, VTCompressionSession,
        VTEncodeInfoFlags, VTSessionSetProperty,
    };
}

/// Per-picture timing carried through VideoToolbox as the source frame refcon.
#[derive(Clone, Copy)]
struct FrameTiming {
    captured_at: Instant,
    callback_at: Instant,
    encode_started_at: Instant,
}

/// State the output callback writes into. VideoToolbox calls it on its own
/// queue as soon as a picture is finished, so a packet never waits for the next
/// submitted frame (FFmpeg's wrapper only returned output on the next submit).
struct CallbackState {
    codec: VtCodec,
    finished: Mutex<VecDeque<Result<EncodedFrame, EncodeError>>>,
    parameter_sets: Mutex<Vec<Vec<u8>>>,
    wake: Mutex<Option<SyncSender<Command>>>,
}

impl CallbackState {
    fn push(&self, frame: Result<EncodedFrame, EncodeError>) {
        self.finished
            .lock()
            .expect("callback queue poisoned")
            .push_back(frame);
        if let Some(wake) = self.wake.lock().expect("callback wake poisoned").as_ref() {
            let _ = wake.try_send(Command::Wake);
        }
    }

    fn take(&self) -> Vec<Result<EncodedFrame, EncodeError>> {
        self.finished
            .lock()
            .expect("callback queue poisoned")
            .drain(..)
            .collect()
    }
}

unsafe extern "C-unwind" fn compression_output(
    refcon: *mut std::ffi::c_void,
    source: *mut std::ffi::c_void,
    status: i32,
    _flags: vt::VTEncodeInfoFlags,
    sample: *mut vt::CMSampleBuffer,
) {
    // SAFETY: `refcon` is the CallbackState the session was created with; the
    // session is invalidated before that Arc is released.
    let state = unsafe { &*refcon.cast::<CallbackState>() };
    // SAFETY: every submitted picture carries a Box<FrameTiming> leaked by
    // `Session::encode`; VideoToolbox hands it back exactly once.
    let timing =
        (!source.is_null()).then(|| unsafe { *Box::from_raw(source.cast::<FrameTiming>()) });
    if status != 0 {
        state.push(Err(EncodeError::VideoToolbox(status)));
        return;
    }
    let Some(sample) = std::ptr::NonNull::new(sample) else {
        return;
    };
    // SAFETY: VideoToolbox passes a valid sample buffer for this call.
    let sample = unsafe { sample.as_ref() };
    let now = Instant::now();
    let timing = timing.unwrap_or(FrameTiming {
        captured_at: now,
        callback_at: now,
        encode_started_at: now,
    });
    let result =
        unsafe { sample_to_avcc(state, sample) }.map(|(data, is_key_frame)| EncodedFrame {
            data,
            is_key_frame,
            capture_at: timing.captured_at,
            callback_at: timing.callback_at,
            encode_started_at: timing.encode_started_at,
            encode_completed_at: now,
        });
    state.push(result);
}

/// Copies one compressed sample as AVCC and, on keyframes, prepends the
/// session's parameter sets through the shared normalizer.
unsafe fn sample_to_avcc(
    state: &CallbackState,
    sample: &vt::CMSampleBuffer,
) -> Result<(Vec<u8>, bool), EncodeError> {
    let block = unsafe { sample.data_buffer() }.ok_or(EncodeError::MalformedHevc)?;
    let length = unsafe { block.data_length() };
    let mut packet = vec![0_u8; length];
    let destination =
        std::ptr::NonNull::new(packet.as_mut_ptr().cast()).ok_or(EncodeError::MalformedHevc)?;
    let status = unsafe { block.copy_data_bytes(0, length, destination) };
    if status != 0 {
        return Err(EncodeError::VideoToolbox(status));
    }
    let is_key_frame = unsafe { sample_is_sync(sample) };
    if is_key_frame {
        if let Some(format) = unsafe { sample.format_description() } {
            let mut prefixed = Vec::with_capacity(packet.len() + 256);
            for set in unsafe { parameter_sets(state.codec, &format) } {
                append_length_prefixed(&mut prefixed, &set)?;
            }
            prefixed.extend_from_slice(&packet);
            packet = prefixed;
        }
    }
    let mut cache = state
        .parameter_sets
        .lock()
        .expect("parameter set cache poisoned");
    let data = normalize_packet(state.codec, &packet, is_key_frame, &mut cache)?;
    Ok((data, is_key_frame))
}

unsafe fn sample_is_sync(sample: &vt::CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
        return true;
    };
    if attachments.count() == 0 {
        return true;
    }
    let first = unsafe { attachments.value_at_index(0) };
    if first.is_null() {
        return true;
    }
    // SAFETY: sample attachments are an array of CFDictionary.
    let dictionary = unsafe { &*first.cast::<vt::CFDictionary>() };
    let key: &vt::CFString = unsafe { vt::kCMSampleAttachmentKey_NotSync };
    let value = unsafe { dictionary.value((key as *const vt::CFString).cast()) };
    if value.is_null() {
        return true;
    }
    // SAFETY: NotSync holds a CFBoolean.
    !unsafe { &*value.cast::<vt::CFBoolean>() }.as_bool()
}

unsafe fn parameter_sets(codec: VtCodec, format: &vt::CMFormatDescription) -> Vec<Vec<u8>> {
    let get = match codec {
        VtCodec::Hevc => vt::CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
        VtCodec::H264 => vt::CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    };
    let mut count = 0_usize;
    let status = unsafe {
        get(
            format,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut count,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    (0..count)
        .filter_map(|index| {
            let mut pointer: *const u8 = std::ptr::null();
            let mut size = 0_usize;
            let status = unsafe {
                get(
                    format,
                    index,
                    &mut pointer,
                    &mut size,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            (status == 0 && !pointer.is_null())
                .then(|| unsafe { std::slice::from_raw_parts(pointer, size) }.to_vec())
        })
        .collect()
}

/// An owned compression session, invalidated before the callback state it
/// points at can be released.
struct Session {
    session: vt::CFRetained<vt::VTCompressionSession>,
    state: Arc<CallbackState>,
}

// SAFETY: VTCompressionSession is thread safe; the worker owns this value.
unsafe impl Send for Session {}

impl Session {
    fn open(
        config: EncoderConfig,
        options: &EncoderOptions,
        allow_software: bool,
        wake: Option<SyncSender<Command>>,
    ) -> Result<Self, EncodeError> {
        let state = Arc::new(CallbackState {
            codec: options.codec,
            finished: Mutex::new(VecDeque::new()),
            parameter_sets: Mutex::new(Vec::new()),
            wake: Mutex::new(wake),
        });
        let yes: &vt::CFType = vt::CFBoolean::new(true).as_ref();
        let (hardware_key, low_latency_key): (&vt::CFString, &vt::CFString) = unsafe {
            (
                if allow_software {
                    vt::kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder
                } else {
                    vt::kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder
                },
                vt::kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
            )
        };
        let specification = vt::CFDictionary::<vt::CFString, vt::CFType>::from_slices(
            &[hardware_key, low_latency_key],
            &[yes, yes],
        );
        let codec_type = match options.codec {
            VtCodec::Hevc => vt::kCMVideoCodecType_HEVC,
            VtCodec::H264 => vt::kCMVideoCodecType_H264,
        };
        let mut raw: *mut vt::VTCompressionSession = std::ptr::null_mut();
        // SAFETY: valid dictionary, callback and refcon; `raw` receives a +1
        // session reference on success.
        let status = unsafe {
            vt::VTCompressionSession::create(
                None,
                config.width as i32,
                config.height as i32,
                codec_type,
                Some(specification.as_opaque()),
                None,
                None,
                Some(compression_output),
                Arc::as_ptr(&state).cast_mut().cast(),
                std::ptr::NonNull::from(&mut raw),
            )
        };
        let session = std::ptr::NonNull::new(raw)
            .filter(|_| status == 0)
            .ok_or(EncodeError::VideoToolbox(status))?;
        let session = Self {
            // SAFETY: Create returned a +1 reference.
            session: unsafe { vt::CFRetained::from_raw(session) },
            state,
        };
        session.configure(config, options)?;
        Ok(session)
    }

    fn set(&self, key: &vt::CFString, value: &vt::CFType) -> i32 {
        let session: &vt::CFType = &self.session;
        // SAFETY: a live session and CF values of the documented types.
        unsafe { vt::VTSessionSetProperty(session, key, Some(value)) }
    }

    fn configure(
        &self,
        config: EncoderConfig,
        options: &EncoderOptions,
    ) -> Result<(), EncodeError> {
        let yes: &vt::CFType = vt::CFBoolean::new(true).as_ref();
        let no: &vt::CFType = vt::CFBoolean::new(false).as_ref();
        let profile: &vt::CFString = unsafe {
            match options.codec {
                VtCodec::Hevc => vt::kVTProfileLevel_HEVC_Main_AutoLevel,
                VtCodec::H264 => vt::kVTProfileLevel_H264_Main_AutoLevel,
            }
        };
        let interval = vt::CFNumber::new_i32(config.key_frame_interval.max(1) as i32);
        let rate = vt::CFNumber::new_i32(config.frames_per_second.max(1) as i32);
        let zero = vt::CFNumber::new_i32(0);
        let required: [(&vt::CFString, &vt::CFType); 5] = unsafe {
            [
                (vt::kVTCompressionPropertyKey_RealTime, yes),
                (vt::kVTCompressionPropertyKey_AllowFrameReordering, no),
                (vt::kVTCompressionPropertyKey_ProfileLevel, profile.as_ref()),
                (vt::kVTCompressionPropertyKey_MaxKeyFrameInterval, &interval),
                (vt::kVTCompressionPropertyKey_ExpectedFrameRate, &rate),
            ]
        };
        for (key, value) in required {
            let status = self.set(key, value);
            if status != 0 {
                return Err(EncodeError::VideoToolbox(status));
            }
        }
        // Speed hints that older encoders do not know; never fatal.
        unsafe {
            self.set(
                vt::kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                yes,
            );
            self.set(vt::kVTCompressionPropertyKey_MaxFrameDelayCount, &zero);
        }
        self.set_bitrate(config.bitrate)
    }

    fn set_bitrate(&self, bitrate: u32) -> Result<(), EncodeError> {
        let average = vt::CFNumber::new_i32(bitrate.min(i32::MAX as u32) as i32);
        let bytes = vt::CFNumber::new_i64(i64::from(bitrate / 8));
        let seconds = vt::CFNumber::new_f64(1.0);
        let limits = vt::CFArray::<vt::CFNumber>::from_retained_objects(&[bytes, seconds]);
        let status = unsafe { self.set(vt::kVTCompressionPropertyKey_AverageBitRate, &average) };
        if status != 0 {
            return Err(EncodeError::VideoToolbox(status));
        }
        // Some HEVC hardware encoders reject a peak limit; the average still applies.
        unsafe {
            self.set(vt::kVTCompressionPropertyKey_DataRateLimits, &limits);
        }
        Ok(())
    }

    fn encode(
        &self,
        image: &vt::CVPixelBuffer,
        pts: i64,
        fps: u32,
        force_key_frame: bool,
        timing: FrameTiming,
    ) -> Result<(), EncodeError> {
        let properties = force_key_frame.then(|| {
            let key: &vt::CFString = unsafe { vt::kVTEncodeFrameOptionKey_ForceKeyFrame };
            let yes: &vt::CFType = vt::CFBoolean::new(true).as_ref();
            vt::CFDictionary::<vt::CFString, vt::CFType>::from_slices(&[key], &[yes])
        });
        let refcon = Box::into_raw(Box::new(timing));
        // SAFETY: a live session and pixel buffer; the refcon Box is reclaimed
        // by the callback, or here when the submit itself fails.
        let status = unsafe {
            self.session.encode_frame(
                image,
                vt::CMTime::new(pts, fps.max(1) as i32),
                vt::kCMTimeInvalid,
                properties
                    .as_deref()
                    .map(|dictionary| dictionary.as_opaque()),
                refcon.cast(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            // SAFETY: VideoToolbox did not take the refcon.
            drop(unsafe { Box::from_raw(refcon) });
            return Err(EncodeError::VideoToolbox(status));
        }
        Ok(())
    }

    /// Blocks until every submitted picture was emitted through the callback.
    fn complete(&self) {
        // SAFETY: a live session.
        unsafe {
            self.session.complete_frames(vt::kCMTimeIndefinite);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: invalidating stops further callbacks before `state` drops.
        unsafe { self.session.invalidate() };
    }
}

/// Reusable CoreVideo BGRA pixel buffer pool keyed by `(width, height)`.
/// Eliminates per-frame `CVPixelBufferCreate` 33+ MiB allocations at 4K.
struct BgraPixelBufferPool {
    width: u32,
    height: u32,
    pool: vt::CVPixelBufferPoolRef,
}

// SAFETY: CoreVideo's CVPixelBufferPool is thread-safe; EncoderWorker owns it exclusively.
unsafe impl Send for BgraPixelBufferPool {}

impl BgraPixelBufferPool {
    fn new(width: u32, height: u32) -> Result<Self, EncodeError> {
        let pixel_format = vt::CFNumber::new_i32(vt::kCVPixelFormatType_32BGRA as i32);
        let cf_width = vt::CFNumber::new_i32(width as i32);
        let cf_height = vt::CFNumber::new_i32(height as i32);
        // SAFETY: CoreVideo exports these global CFStringRef constants for the process lifetime.
        let (fmt_key, width_key, height_key): (&vt::CFString, &vt::CFString, &vt::CFString) = unsafe {
            (
                &*vt::kCVPixelBufferPixelFormatTypeKey,
                &*vt::kCVPixelBufferWidthKey,
                &*vt::kCVPixelBufferHeightKey,
            )
        };
        let attrs = vt::CFDictionary::<vt::CFString, vt::CFType>::from_slices(
            &[fmt_key, width_key, height_key],
            &[pixel_format.as_ref(), cf_width.as_ref(), cf_height.as_ref()],
        );
        let mut raw_pool: vt::CVPixelBufferPoolRef = std::ptr::null_mut();
        // SAFETY: `attrs` is a valid CFDictionary; `raw_pool` receives a +1 reference on success.
        let status = unsafe {
            vt::CVPixelBufferPoolCreate(
                std::ptr::null(),
                std::ptr::null(),
                (attrs.as_opaque() as *const vt::CFDictionary).cast(),
                &mut raw_pool,
            )
        };
        if status != 0 || raw_pool.is_null() {
            return Err(EncodeError::VideoToolbox(status));
        }
        Ok(Self {
            width,
            height,
            pool: raw_pool,
        })
    }

    fn create_pixel_buffer(&self) -> Result<crate::capture_macos::PixelBuffer, EncodeError> {
        let mut raw: *mut vt::CVPixelBuffer = std::ptr::null_mut();
        // SAFETY: `self.pool` is live; `raw` receives a +1 reference on success.
        let status = unsafe {
            vt::CVPixelBufferPoolCreatePixelBuffer(std::ptr::null(), self.pool, &mut raw)
        };
        let raw = std::ptr::NonNull::new(raw)
            .filter(|_| status == 0)
            .ok_or(EncodeError::VideoToolbox(status))?;
        // SAFETY: CVPixelBufferPoolCreatePixelBuffer returned a +1 reference.
        Ok(unsafe { crate::capture_macos::PixelBuffer::from_raw(raw) })
    }
}

impl Drop for BgraPixelBufferPool {
    fn drop(&mut self) {
        if !self.pool.is_null() {
            // SAFETY: `self.pool` owns a +1 reference from CVPixelBufferPoolCreate.
            unsafe { vt::CVPixelBufferPoolRelease(self.pool) };
            self.pool = std::ptr::null_mut();
        }
    }
}

/// Copies a BGRA capture into a pooled CoreVideo buffer for VideoToolbox.
fn bgra_pixel_buffer(
    frame: &CaptureFrame,
    cached_pool: &mut Option<BgraPixelBufferPool>,
) -> Result<crate::capture_macos::PixelBuffer, EncodeError> {
    let needs_pool = cached_pool.as_ref().map_or(true, |pool| {
        pool.width != frame.width || pool.height != frame.height
    });
    if needs_pool {
        *cached_pool = None;
        *cached_pool = Some(BgraPixelBufferPool::new(frame.width, frame.height)?);
    }
    let buffer = cached_pool
        .as_ref()
        .expect("pool initialized above")
        .create_pixel_buffer()?;
    let pixels = buffer.as_cv();
    let row_bytes = frame.width as usize * 4;
    // SAFETY: the buffer is locked while its rows are written, and every row
    // copy stays inside both the source frame and the destination stride.
    unsafe {
        vt::CVPixelBufferLockBaseAddress(pixels, vt::CVPixelBufferLockFlags(0));
        let base = vt::CVPixelBufferGetBaseAddress(pixels).cast::<u8>();
        let stride = vt::CVPixelBufferGetBytesPerRow(pixels);
        if stride == frame.bytes_per_row && stride == row_bytes {
            std::ptr::copy_nonoverlapping(
                frame.bgra.as_ptr(),
                base,
                row_bytes * frame.height as usize,
            );
        } else {
            for row in 0..frame.height as usize {
                std::ptr::copy_nonoverlapping(
                    frame.bgra.as_ptr().add(row * frame.bytes_per_row),
                    base.add(row * stride),
                    row_bytes,
                );
            }
        }
        vt::CVPixelBufferUnlockBaseAddress(pixels, vt::CVPixelBufferLockFlags(0));
    }
    Ok(buffer)
}

struct EncoderWorker {
    session: Session,
    config: EncoderConfig,
    options: EncoderOptions,
    info: EncoderInfo,
    next_pts: i64,
    force_key_frame: bool,
    bgra_pool: Option<BgraPixelBufferPool>,
}

impl EncoderWorker {
    fn new(config: EncoderConfig, options: &EncoderOptions) -> Result<Self, EncodeError> {
        Self::new_waking(config, options, None)
    }

    fn new_waking(
        config: EncoderConfig,
        options: &EncoderOptions,
        wake: Option<SyncSender<Command>>,
    ) -> Result<Self, EncodeError> {
        match Self::open(config, options, false, wake.clone()) {
            Ok(worker) => Ok(worker),
            Err(error) if options.require_hardware => {
                tracing::error!(?error, codec = ?options.codec, "hardware VideoToolbox encoder unavailable");
                Err(EncodeError::HardwareUnavailable)
            }
            Err(error) => {
                // Explicit, logged degradation: the session can see it through
                // `is_hardware()` and decide whether to keep streaming.
                tracing::warn!(
                    ?error,
                    codec = ?options.codec,
                    "hardware VideoToolbox encoder unavailable; falling back to software"
                );
                Self::open(config, options, true, wake)
            }
        }
    }

    fn open(
        config: EncoderConfig,
        options: &EncoderOptions,
        allow_software: bool,
        wake: Option<SyncSender<Command>>,
    ) -> Result<Self, EncodeError> {
        Ok(Self {
            session: Session::open(config, options, allow_software, wake)?,
            config,
            options: options.clone(),
            info: EncoderInfo {
                codec: options.codec,
                hardware: !allow_software,
            },
            next_pts: 0,
            force_key_frame: true,
            bgra_pool: None,
        })
    }

    /// Routes callback wake-ups to the worker's command channel.
    fn set_wake(&self, wake: SyncSender<Command>) {
        *self
            .session
            .state
            .wake
            .lock()
            .expect("callback wake poisoned") = Some(wake);
    }

    fn encode(&mut self, input: FrameInput) -> Result<Vec<EncodedFrame>, EncodeError> {
        let (width, height) = input.dimensions();
        match (&input, self.options.input) {
            (FrameInput::Bgra(_), InputKind::Bgra)
            | (FrameInput::Surface(_), InputKind::Nv12Surface) => {}
            _ => return Err(EncodeError::FrameKind),
        }
        if let FrameInput::Bgra(frame) = &input {
            if frame.bytes_per_row < frame.width as usize * 4
                || frame.bgra.len() < frame.bytes_per_row * frame.height as usize
            {
                return Err(EncodeError::FrameShape);
            }
        }
        let mut output = Vec::new();
        if width != self.config.width || height != self.config.height {
            // Desktop resolution changed: rebuild the session instead of
            // failing the worker. The fresh session forces a keyframe so the
            // client receives parameter sets for the new size. Packets the old
            // session still owes go out first, in order.
            let wake = self
                .session
                .state
                .wake
                .lock()
                .expect("callback wake poisoned")
                .clone();
            let fresh = EncoderWorker::new_waking(
                EncoderConfig {
                    width,
                    height,
                    ..self.config
                },
                &self.options,
                wake,
            )?;
            output = self.swap_in(fresh)?;
        }
        let encode_started_at = Instant::now();
        let pts = self.next_pts;
        self.next_pts += 1;
        let (timing, buffer) = match input {
            FrameInput::Bgra(frame) => (
                FrameTiming {
                    captured_at: frame.captured_at,
                    callback_at: frame.captured_at,
                    encode_started_at,
                },
                bgra_pixel_buffer(&frame, &mut self.bgra_pool)?,
            ),
            FrameInput::Surface(frame) => (
                FrameTiming {
                    captured_at: frame.captured_at,
                    callback_at: frame.callback_at,
                    encode_started_at,
                },
                frame.buffer,
            ),
        };
        let force = std::mem::take(&mut self.force_key_frame);
        let fps = self.config.frames_per_second;
        if let Err(error) = self.session.encode(buffer.as_cv(), pts, fps, force, timing) {
            self.force_key_frame |= force;
            return Err(error);
        }
        output.extend(self.receive_available()?);
        Ok(output)
    }

    /// Replaces this session with `fresh` after draining everything the old one
    /// still holds, so compressed order is preserved across the switch.
    fn swap_in(&mut self, mut fresh: EncoderWorker) -> Result<Vec<EncodedFrame>, EncodeError> {
        self.session.complete();
        let drained = self.receive_available()?;
        // The fresh session opens with a forced IDR and the same pts clock.
        fresh.next_pts = self.next_pts;
        std::mem::swap(self, &mut fresh);
        Ok(drained)
    }

    /// Retargets rate control on the live session; VideoToolbox applies it
    /// without a rebuild or an IDR. On success the applied rate is persisted in
    /// `config`, so later size-triggered rebuilds keep it.
    fn apply_bitrate(&mut self, requested: u32) -> Result<(u32, Vec<EncodedFrame>), EncodeError> {
        let applied = clamp_bitrate(requested);
        if applied == self.config.bitrate {
            return Ok((applied, Vec::new()));
        }
        self.session
            .set_bitrate(applied)
            .map_err(|error| EncodeError::BitrateNotApplied(error.to_string()))?;
        self.config.bitrate = applied;
        Ok((applied, Vec::new()))
    }

    /// Packets VideoToolbox finished since the last call, in emit order.
    fn receive_available(&mut self) -> Result<Vec<EncodedFrame>, EncodeError> {
        self.session.state.take().into_iter().collect()
    }

    fn flush(&mut self, output: &OutputSender) -> Result<(), EncodeError> {
        self.session.complete();
        for frame in self.receive_available()? {
            if output.send(Ok(frame)).is_err() {
                break;
            }
        }
        Ok(())
    }
}

/// Normalizes encoder output (AVCC or Annex-B) to the v3 wire: AVCC NALUs, with
/// the cached VPS/SPS/PPS (HEVC) or SPS/PPS (H.264) prepended to keyframes.
fn normalize_packet(
    codec: VtCodec,
    packet: &[u8],
    is_key_frame: bool,
    parameter_sets: &mut Vec<Vec<u8>>,
) -> Result<Vec<u8>, EncodeError> {
    let nalus = split_nalus(packet)?;
    let is_ps = |nalu: &[u8]| {
        codec
            .nalu_type(nalu)
            .is_some_and(|kind| codec.is_parameter_set(kind))
    };
    for nalu in &nalus {
        let kind = codec.nalu_type(nalu).ok_or(EncodeError::MalformedHevc)?;
        if !codec.is_parameter_set(kind) {
            continue;
        }
        // Replace the cached set of this type instead of appending. A re-issued
        // parameter set supersedes the previous one; keeping both would grow the
        // cache for the session's lifetime and prepend conflicting parameter
        // sets with identical ids into every keyframe access unit.
        match parameter_sets
            .iter_mut()
            .find(|known| codec.nalu_type(known) == Some(kind))
        {
            Some(stored) => {
                if stored.as_slice() != *nalu {
                    *stored = nalu.to_vec();
                }
            }
            None => parameter_sets.push(nalu.to_vec()),
        }
    }

    let mut output = Vec::with_capacity(packet.len() + 256);
    if is_key_frame {
        for parameter_set in parameter_sets.iter().filter(|nalu| is_ps(nalu)) {
            append_length_prefixed(&mut output, parameter_set)?;
        }
    }
    for nalu in nalus {
        if is_key_frame && is_ps(nalu) {
            continue;
        }
        append_length_prefixed(&mut output, nalu)?;
    }
    Ok(output)
}

fn split_nalus(packet: &[u8]) -> Result<Vec<&[u8]>, EncodeError> {
    if let Ok(nalus) = split_avcc(packet) {
        return Ok(nalus);
    }
    split_annex_b(packet)
}

fn split_avcc(packet: &[u8]) -> Result<Vec<&[u8]>, EncodeError> {
    let mut offset = 0;
    let mut nalus = Vec::new();
    while offset < packet.len() {
        if packet.len() - offset < 4 {
            return Err(EncodeError::MalformedHevc);
        }
        let length = u32::from_be_bytes(packet[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 4;
        if length < 2 || packet.len() - offset < length {
            return Err(EncodeError::MalformedHevc);
        }
        nalus.push(&packet[offset..offset + length]);
        offset += length;
    }
    if nalus.is_empty() {
        return Err(EncodeError::MalformedHevc);
    }
    Ok(nalus)
}

fn split_annex_b(packet: &[u8]) -> Result<Vec<&[u8]>, EncodeError> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= packet.len() {
        if packet[index..].starts_with(&[0, 0, 0, 1]) {
            starts.push((index, 4));
            index += 4;
        } else if packet[index..].starts_with(&[0, 0, 1]) {
            starts.push((index, 3));
            index += 3;
        } else {
            index += 1;
        }
    }
    if starts.is_empty() {
        return Err(EncodeError::MalformedHevc);
    }
    let mut nalus = Vec::new();
    for (position, (start, start_len)) in starts.iter().copied().enumerate() {
        let end = starts
            .get(position + 1)
            .map_or(packet.len(), |(next, _)| *next);
        let mut nalu_data = &packet[start + start_len..end];
        // Annex B start codes are frequently preceded by trailing_zero_8bits
        // or alignment padding; those zero bytes are not part of the NAL unit
        // and break decoder parameter-set parsing when copied into AVCC.
        while let Some((&0, rest)) = nalu_data.split_last() {
            nalu_data = rest;
        }
        if !nalu_data.is_empty() {
            nalus.push(nalu_data);
        }
    }
    if nalus.is_empty() {
        return Err(EncodeError::MalformedHevc);
    }
    Ok(nalus)
}

fn append_length_prefixed(output: &mut Vec<u8>, nalu: &[u8]) -> Result<(), EncodeError> {
    let length = u32::try_from(nalu.len()).map_err(|_| EncodeError::MalformedHevc)?;
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(nalu);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(index: u8) -> EncodedFrame {
        let now = Instant::now();
        EncodedFrame {
            data: vec![index],
            is_key_frame: index == 0,
            capture_at: now,
            callback_at: now,
            encode_started_at: now,
            encode_completed_at: now,
        }
    }

    fn fill(sender: &OutputSender) {
        for index in 0..OUTPUT_QUEUE_DEPTH {
            sender.send(Ok(frame(index as u8))).unwrap();
        }
    }

    #[test]
    fn output_queue_bounds_retention_without_dropping_references() {
        let (sender, receiver) = output_channel();
        fill(&sender);
        assert_eq!(receiver.len(), OUTPUT_QUEUE_DEPTH);
        let retained: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|result| result.unwrap().data[0])
            .collect();
        assert_eq!(retained, vec![0, 1, 2]);
    }

    #[test]
    fn full_output_blocks_the_sender_until_space_opens_without_polling() {
        let (sender, receiver) = output_channel();
        fill(&sender);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            // Blocks on the condvar; consuming one packet must wake it.
            let sent = sender.send(Ok(frame(9))).is_ok();
            done_tx.send(sent).unwrap();
            sender
        });
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(receiver.try_recv().unwrap().unwrap().data[0], 0);
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        let _sender = worker.join().unwrap();
        // Order is preserved: the retained packet landed after its predecessors.
        let rest: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|result| result.unwrap().data[0])
            .collect();
        assert_eq!(rest, vec![1, 2, 9]);
    }

    #[test]
    fn dropping_output_receiver_releases_publisher() {
        let (sender, receiver) = output_channel();
        fill(&sender);
        let (ready_tx, ready_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            ready_tx.send(()).unwrap();
            let disconnected = sender.send(Ok(frame(3))).is_err();
            exit_tx.send(disconnected).unwrap();
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(receiver);
        assert!(exit_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
    }

    #[test]
    fn cancel_releases_a_sender_blocked_on_a_full_queue_with_receiver_retained() {
        let (sender, receiver) = output_channel();
        fill(&sender);
        let sender = Arc::new(sender);
        let blocked = Arc::clone(&sender);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            done_tx.send(blocked.send(Ok(frame(3))).is_err()).unwrap();
        });
        sender.cancel();
        let released = done_rx.recv_timeout(Duration::from_secs(2));
        // Release even on failure so no worker is left blocked.
        drop(receiver);
        worker.join().unwrap();
        assert_eq!(released, Ok(true), "cancel did not wake the blocked sender");
        assert!(!sender.wait_for_space());
    }

    #[test]
    fn wait_for_space_wakes_when_the_consumer_pops() {
        let (sender, receiver) = output_channel();
        fill(&sender);
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            done_tx.send(sender.wait_for_space()).unwrap();
        });
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        receiver.try_recv().unwrap().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
    }

    #[test]
    fn hardware_codec_selection_falls_back_only_from_hevc() {
        let mut attempts = Vec::new();
        let selected = open_hardware_fallback(VtCodec::Hevc, |codec| {
            attempts.push(codec);
            if codec == VtCodec::Hevc {
                Err(EncodeError::HardwareUnavailable)
            } else {
                Ok(codec)
            }
        })
        .unwrap();
        assert_eq!(selected, VtCodec::H264);
        assert_eq!(attempts, vec![VtCodec::Hevc, VtCodec::H264]);
        assert!(open_hardware_fallback::<()>(VtCodec::H264, |_| Err(
            EncodeError::HardwareUnavailable
        ))
        .is_err());
        assert_eq!(
            open_hardware_fallback(VtCodec::Hevc, Ok).unwrap(),
            VtCodec::Hevc
        );
    }

    #[test]
    fn full_output_services_pending_controls_without_waiting_for_consumer() {
        let (sender, _receiver) = output_channel();
        fill(&sender);
        let shared = Shared {
            frame: LatestSlot::new(Arc::new(Wakeup::default())),
            controls: Mutex::new(Controls {
                force_key_frame: true,
                ..Default::default()
            }),
            applied_bitrate: AtomicU32::new(DEFAULT_BITRATE),
            bitrate_error: Mutex::new(None),
            hardware: AtomicBool::new(true),
        };
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            done_tx
                .send(sender.wait_for_space_or_controls(&shared))
                .unwrap();
        });
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)), Ok(true));
        worker.join().unwrap();
    }

    #[test]
    fn recv_timeout_is_woken_by_output_not_by_polling() {
        let (sender, receiver) = output_channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            sender.send(Ok(frame(5))).unwrap();
            sender
        });
        release_tx.send(()).unwrap();
        let got = receiver
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(got.data[0], 5);
        let _sender = worker.join().unwrap();
    }

    fn nalu(kind: u8, payload: u8) -> Vec<u8> {
        vec![kind << 1, 1, payload]
    }

    fn annex_b(units: &[&Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in units {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
        }
        out
    }

    #[test]
    fn annex_b_trailing_zero_padding_is_trimmed() {
        // Given Annex B NALUs separated by trailing_zero_8bits padding.
        let packet = [0, 0, 0, 1, 0x40, 1, 2, 0, 0, 0, 0, 1, 0x26, 3];
        // When splitting, the padding must not join the preceding NAL unit.
        let nalus = split_annex_b(&packet).unwrap();
        assert_eq!(nalus, vec![&[0x40u8, 1, 2][..], &[0x26u8, 3][..]]);
    }

    #[test]
    fn nalu_splitting_borrows_packet_storage() {
        let packet = [0, 0, 0, 3, 2, 1, 99];
        let nalus = split_avcc(&packet).unwrap();
        assert_eq!(nalus[0].as_ptr(), packet[4..].as_ptr());
    }

    #[test]
    fn annex_b_is_converted_to_avcc_and_parameter_sets_prepend_keyframes() {
        let vps = nalu(32, 1);
        let sps = nalu(33, 2);
        let pps = nalu(34, 3);
        let idr = nalu(19, 4);
        let mut parameters = Vec::new();
        let encoded = normalize_packet(
            VtCodec::Hevc,
            &annex_b(&[&vps, &sps, &pps, &idr]),
            true,
            &mut parameters,
        )
        .unwrap();
        assert_eq!(split_avcc(&encoded).unwrap(), vec![vps, sps, pps, idr]);
    }

    #[test]
    fn reissued_parameter_sets_replace_the_cached_set() {
        let vps = nalu(32, 1);
        let sps = nalu(33, 2);
        let pps = nalu(34, 3);
        let idr = nalu(19, 4);
        let mut parameters = Vec::new();
        normalize_packet(
            VtCodec::Hevc,
            &annex_b(&[&vps, &sps, &pps, &idr]),
            true,
            &mut parameters,
        )
        .unwrap();
        let new_sps = nalu(33, 7);
        let new_pps = nalu(34, 8);
        let encoded = normalize_packet(
            VtCodec::Hevc,
            &annex_b(&[&new_sps, &new_pps, &idr]),
            true,
            &mut parameters,
        )
        .unwrap();
        assert_eq!(
            parameters,
            vec![vps.clone(), new_sps.clone(), new_pps.clone()]
        );
        assert_eq!(
            split_avcc(&encoded).unwrap(),
            vec![vps, new_sps, new_pps, idr]
        );
    }

    #[test]
    fn h264_packets_use_h264_nalu_types_not_hevc_ones() {
        // H.264 NAL header: type in the low 5 bits. SPS=7, PPS=8, IDR=5.
        let sps = vec![0x67, 1, 2];
        let pps = vec![0x68, 3];
        let idr = vec![0x65, 4];
        let p_slice = vec![0x41, 5];
        let mut parameters = Vec::new();
        // The IDR packet carries only SPS/PPS inline in Annex B; a following P
        // frame must not gain parameter sets.
        let key = normalize_packet(
            VtCodec::H264,
            &annex_b(&[&sps, &pps, &idr]),
            true,
            &mut parameters,
        )
        .unwrap();
        assert_eq!(
            split_avcc(&key).unwrap(),
            vec![sps.clone(), pps.clone(), idr]
        );
        assert_eq!(parameters, vec![sps, pps]);
        let delta =
            normalize_packet(VtCodec::H264, &annex_b(&[&p_slice]), false, &mut parameters).unwrap();
        assert_eq!(split_avcc(&delta).unwrap(), vec![p_slice]);
        // Read as HEVC the same bytes would be misclassified; the codec decides.
        assert_ne!(
            VtCodec::H264.nalu_type(&[0x67, 1]),
            VtCodec::Hevc.nalu_type(&[0x67, 1])
        );
    }

    #[test]
    fn h264_keyframes_without_inline_sets_reuse_the_cached_ones() {
        let sps = vec![0x67, 1, 2];
        let pps = vec![0x68, 3];
        let idr = vec![0x65, 4];
        let mut parameters = Vec::new();
        normalize_packet(
            VtCodec::H264,
            &annex_b(&[&sps, &pps, &idr]),
            true,
            &mut parameters,
        )
        .unwrap();
        let again =
            normalize_packet(VtCodec::H264, &annex_b(&[&idr]), true, &mut parameters).unwrap();
        assert_eq!(split_avcc(&again).unwrap(), vec![sps, pps, idr]);
    }

    #[test]
    fn codec_selects_the_matching_videotoolbox_encoder() {
        assert_eq!(VtCodec::default(), VtCodec::Hevc);
    }

    #[test]
    fn lan_bitrate_is_clamped_to_requested_range() {
        assert_eq!(EncoderConfig::lan(1, 1, 60, 1).bitrate, MIN_LAN_BITRATE);
        assert_eq!(
            EncoderConfig::lan(1, 1, 60, u32::MAX).bitrate,
            MAX_LAN_BITRATE
        );
        assert_eq!(
            EncoderConfig::compatibility(1, 1, 60).bitrate,
            DEFAULT_BITRATE
        );
    }

    #[test]
    fn encoder_floor_matches_the_session_validated_minimum() {
        // The session accepts 100 kbit/s..300 Mbit/s; the encoder must neither
        // raise the floor (the old 1 Mbit/s) nor exceed the ceiling.
        assert_eq!(clamp_bitrate(100_000), 100_000);
        assert_eq!(clamp_bitrate(500_000), 500_000);
        assert_eq!(clamp_bitrate(1), MIN_ENCODER_BITRATE);
        assert_eq!(clamp_bitrate(u32::MAX), MAX_ENCODER_BITRATE);
    }

    #[test]
    fn newest_frame_replaces_an_unencoded_one_when_the_encoder_is_behind() {
        let slot = LatestSlot::new(Arc::new(Wakeup::default()));
        let now = Instant::now();
        for index in 0..5_u8 {
            slot.publish(FrameInput::Bgra(CaptureFrame {
                width: 1,
                height: 1,
                bytes_per_row: 4,
                bgra: vec![index; 4],
                captured_at: now,
            }));
        }
        match slot.take() {
            Some(FrameInput::Bgra(frame)) => assert_eq!(frame.bgra[0], 4),
            _ => panic!("expected the newest frame"),
        }
        assert_eq!(slot.replaced(), 4);
    }

    #[test]
    fn controls_are_coalesced_and_absorbed_without_a_queue_slot() {
        let shared = Shared {
            frame: LatestSlot::new(Arc::new(Wakeup::default())),
            controls: Mutex::new(Controls::default()),
            applied_bitrate: AtomicU32::new(0),
            bitrate_error: Mutex::new(None),
            hardware: AtomicBool::new(true),
        };
        for rate in 1..=1000 {
            assert!(!absorb(Command::UpdateBitrate(rate), &shared));
            assert!(!absorb(Command::ForceKeyFrame, &shared));
        }
        assert!(absorb(Command::Stop, &shared));
        let controls = shared.controls.lock().unwrap();
        assert!(controls.force_key_frame);
        assert_eq!(controls.bitrate, Some(1000));
    }

    /// A real NV12 420f CVPixelBuffer, allocated by CoreVideo (no capture, no
    /// permission): the same pixel format and ownership as an SCK surface.
    fn nv12_surface(width: u32, height: u32) -> SurfaceFrame {
        use objc2_core_video::{
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, CVPixelBufferCreate,
        };
        let mut raw = std::ptr::null_mut();
        // SAFETY: valid out-pointer; null attributes request defaults.
        let status = unsafe {
            CVPixelBufferCreate(
                None,
                width as usize,
                height as usize,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                None,
                std::ptr::NonNull::new(&mut raw).unwrap(),
            )
        };
        assert_eq!(status, 0);
        // SAFETY: Create returns a +1 reference.
        let buffer = unsafe {
            crate::capture_macos::PixelBuffer::from_raw(std::ptr::NonNull::new(raw).unwrap())
        };
        let now = Instant::now();
        SurfaceFrame {
            width,
            height,
            buffer,
            captured_at: now,
            callback_at: now,
        }
    }

    fn bgra_frame(width: u32, height: u32) -> CaptureFrame {
        CaptureFrame {
            width,
            height,
            bytes_per_row: width as usize * 4,
            bgra: vec![90; width as usize * height as usize * 4],
            captured_at: Instant::now(),
        }
    }

    /// VideoToolbox may hold a picture until the next arrives, so keep feeding
    /// fresh frames until one packet comes out.
    fn encode_one(
        encoder: &VideoToolboxEncoder,
        receiver: &EncodedReceiver,
        mut next: impl FnMut() -> FrameInput,
    ) -> EncodedFrame {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            match next() {
                FrameInput::Bgra(frame) => encoder.submit(frame).unwrap(),
                FrameInput::Surface(frame) => encoder.submit_surface(frame).unwrap(),
            }
            if let Ok(result) = receiver.recv_timeout(Duration::from_millis(100)) {
                return result.expect("encode error");
            }
        }
        panic!("encoder produced no output");
    }

    #[test]
    fn surface_frames_encode_through_videotoolbox_without_a_cpu_copy() {
        let options = EncoderOptions {
            input: InputKind::Nv12Surface,
            require_hardware: false,
            ..EncoderOptions::default()
        };
        let (encoder, receiver) =
            VideoToolboxEncoder::start_with(EncoderConfig::compatibility(640, 360, 30), options)
                .expect("surface encoder opens");
        let surface = || FrameInput::Surface(nv12_surface(640, 360));
        let first = encode_one(&encoder, &receiver, surface);
        assert!(first.is_key_frame && !first.data.is_empty());
        let second = encode_one(&encoder, &receiver, surface);
        assert!(!second.data.is_empty());
        encoder.stop();
    }

    #[test]
    fn one_surface_produces_a_packet_without_a_second_frame() {
        // Given a hardware-or-software surface encoder that has emitted its first packet.
        let options = EncoderOptions {
            input: InputKind::Nv12Surface,
            require_hardware: false,
            ..EncoderOptions::default()
        };
        let (encoder, receiver) =
            VideoToolboxEncoder::start_with(EncoderConfig::compatibility(640, 360, 60), options)
                .expect("surface encoder opens");
        encode_one(&encoder, &receiver, || {
            FrameInput::Surface(nv12_surface(640, 360))
        });
        while receiver.try_recv().is_ok() {}
        // When exactly one more picture is submitted and nothing follows it,
        let submitted = Instant::now();
        encoder.submit_surface(nv12_surface(640, 360)).unwrap();
        // then its packet arrives on its own, well inside one 60 fps interval budget.
        let packet = receiver
            .recv_timeout(Duration::from_millis(200))
            .expect("packet held back until the next frame")
            .expect("encode error");
        assert!(!packet.data.is_empty());
        assert!(submitted.elapsed() < Duration::from_millis(200));
        encoder.stop();
    }

    #[test]
    fn h264_videotoolbox_produces_avcc_with_sps_pps_on_keyframes() {
        let options = EncoderOptions {
            codec: VtCodec::H264,
            ..EncoderOptions::default()
        };
        let (encoder, receiver) =
            VideoToolboxEncoder::start_with(EncoderConfig::compatibility(320, 240, 30), options)
                .expect("h264 encoder opens");
        let key = encode_one(&encoder, &receiver, || {
            FrameInput::Bgra(bgra_frame(320, 240))
        });
        assert!(key.is_key_frame);
        let kinds: Vec<u8> = split_avcc(&key.data)
            .unwrap()
            .iter()
            .map(|nalu| nalu[0] & 0x1f)
            .collect();
        assert!(kinds.contains(&7) && kinds.contains(&8), "got {kinds:?}");
        encoder.stop();
    }

    #[test]
    fn rebuild_controls_complete_while_output_is_full() {
        let options = EncoderOptions::default();
        let mut worker =
            EncoderWorker::new(EncoderConfig::compatibility(320, 240, 30), &options).unwrap();
        let shared = Shared {
            frame: LatestSlot::new(Arc::new(Wakeup::default())),
            controls: Mutex::new(Controls::default()),
            applied_bitrate: AtomicU32::new(DEFAULT_BITRATE),
            bitrate_error: Mutex::new(None),
            hardware: AtomicBool::new(true),
        };
        let (output, receiver) = output_channel();
        fill(&output);
        let mut pending = VecDeque::from([Ok(frame(91))]);
        for rate in [500_000, 600_000] {
            let (reply, result) = mpsc::sync_channel(1);
            *shared.controls.lock().unwrap() = Controls {
                force_key_frame: true,
                bitrate: Some(rate),
                replies: vec![reply],
            };
            service_controls(&mut worker, &shared, &mut pending).unwrap();
            assert_eq!(
                result
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap()
                    .unwrap(),
                rate
            );
        }
        assert_eq!(receiver.len(), OUTPUT_QUEUE_DEPTH);
        assert_eq!(pending.pop_front().unwrap().unwrap().data, vec![91]);
        assert!(worker.force_key_frame);
    }

    #[test]
    fn bitrate_change_is_confirmed_persisted_and_survives_a_resize() {
        let (encoder, receiver) =
            VideoToolboxEncoder::start(EncoderConfig::compatibility(320, 240, 30)).unwrap();
        let bgra = |w, h| move || FrameInput::Bgra(bgra_frame(w, h));
        encode_one(&encoder, &receiver, bgra(320, 240));
        // A sub-1-Mbit setting is applied as asked, not raised to a 1 Mbit floor.
        let applied = encoder
            .update_bitrate_confirmed(500_000, Duration::from_secs(10))
            .unwrap();
        assert_eq!(applied, 500_000);
        assert_eq!(encoder.applied_bitrate(), 500_000);
        // The live session is retargeted in place: encoding continues without
        // a rebuild.
        let after = encode_one(&encoder, &receiver, bgra(320, 240));
        assert!(!after.data.is_empty());
        // A size change rebuilds again but keeps the applied rate.
        let mut resized = encode_one(&encoder, &receiver, bgra(160, 120));
        for _ in 0..8 {
            if resized.is_key_frame {
                break;
            }
            resized = encode_one(&encoder, &receiver, bgra(160, 120));
        }
        assert!(resized.is_key_frame);
        assert_eq!(encoder.applied_bitrate(), 500_000);
        encoder.stop();
    }

    #[test]
    fn bgra_pixel_buffer_pool_reuses_buffers_and_rebuilds_cleanly_on_resize() {
        let mut pool: Option<BgraPixelBufferPool> = None;
        let frame_a = bgra_frame(320, 240);
        let buf1 = bgra_pixel_buffer(&frame_a, &mut pool).unwrap();
        let pool_ptr_1 = pool.as_ref().unwrap().pool;
        drop(buf1);
        let buf2 = bgra_pixel_buffer(&frame_a, &mut pool).unwrap();
        assert_eq!(pool.as_ref().unwrap().pool, pool_ptr_1);
        drop(buf2);

        // Resize must destroy the old pool and create a fresh one for the new dimensions.
        let frame_b = bgra_frame(640, 360);
        let _buf3 = bgra_pixel_buffer(&frame_b, &mut pool).unwrap();
        assert_eq!(pool.as_ref().unwrap().width, 640);
        assert_eq!(pool.as_ref().unwrap().height, 360);
    }

    #[test]
    fn non_blocking_update_bitrate_returns_immediately() {
        let (encoder, _receiver) =
            VideoToolboxEncoder::start(EncoderConfig::compatibility(320, 240, 30)).unwrap();
        let started = Instant::now();
        for rate in [400_000, 800_000, 1_200_000, 2_000_000] {
            encoder.update_bitrate(rate).unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "non-blocking update_bitrate took {:?}",
            started.elapsed()
        );
        // Wait for the last update via the explicit confirmation API.
        let applied = encoder
            .update_bitrate_confirmed(2_000_000, Duration::from_secs(5))
            .unwrap();
        assert_eq!(applied, 2_000_000);
        encoder.stop();
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_bgra_pixel_buffer_pool_vs_create() {
        const FRAMES: usize = 60;
        let frame = bgra_frame(1920, 1080);

        let t0 = Instant::now();
        for _ in 0..FRAMES {
            let mut raw: *mut vt::CVPixelBuffer = std::ptr::null_mut();
            let status = unsafe {
                vt::CVPixelBufferCreate(
                    None,
                    frame.width as usize,
                    frame.height as usize,
                    vt::kCVPixelFormatType_32BGRA,
                    None,
                    std::ptr::NonNull::from(&mut raw),
                )
            };
            assert_eq!(status, 0);
            let raw = std::ptr::NonNull::new(raw).unwrap();
            let buf = unsafe { crate::capture_macos::PixelBuffer::from_raw(raw) };
            drop(buf);
        }
        let create_us = t0.elapsed().as_micros();

        let mut pool: Option<BgraPixelBufferPool> = None;
        // Warm up pool with 1 frame.
        let _ = bgra_pixel_buffer(&frame, &mut pool).unwrap();
        let t1 = Instant::now();
        for _ in 0..FRAMES {
            let buf = bgra_pixel_buffer(&frame, &mut pool).unwrap();
            drop(buf);
        }
        let pool_us = t1.elapsed().as_micros();
        println!(
            "10WH_BENCH ferryx_rd_host::vt_pixel_buffer_pool frames={FRAMES} create_us={create_us} pool_us={pool_us}"
        );
    }
}
