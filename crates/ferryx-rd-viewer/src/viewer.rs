//! The per-session media pipeline. `ferryx-rd-recv` owns `ClientSession` I/O (control
//! events, UDP media, audio, cursor and clipboard) and admits encoded frames into the
//! shared frame queue; `ferryx-rd-decode` pops them, decodes and presents through the
//! native surface when one is attached, else as JPEG on the frame channel. Neither thread
//! waits on the other except through the queue, so a slow decode never stalls receive.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use ferryx_rd_app::frame_queue::{FrameQueue, FrameQueueConfig, PlayoutMode, QueuedFrame};
use ferryx_rd_app::{ClientSession, PairingRecord, ReconnectState, SessionEvent};
use ferryx_rd_decode::{
    detect_codec, CodecKind, DecodedVideoFrame, HardwareAcceleration, HevcDecoder, Nv12FrameRef,
};
use ferryx_rd_proto::{
    ControlMessage, DisplayModeStatus, StreamCodecPreference, StreamOptionsActive,
    StreamOptionsRequest, StreamPath, ViewerTimingReport,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, Response};

use crate::media::{RdAudioPlayer, RdClipboardBridge, RdCursorEncoder};
use crate::mic::{CpalMicSource, MicTransport, RdMicState, RdMicUplink};
use crate::surface::RdNativeSurface;
use crate::viewer_mic::{MicPane, MicReporter, MicSessionGuard, SWITCHBOARD};
use crate::wire::{self, RdDisplayInfo, RdDisplayModes, RdSessionMeta};
use ferryx_rd_app::ipc_codec::{CodecAction, RdCodecPolicy};
use ferryx_rd_app::ipc_stats::RdTelemetry;

/// JPEG quality the frame channel starts with, and the default presentation cap
/// (`0` follows the window refresh rate instead of a fixed ceiling).
pub const DEFAULT_JPEG_QUALITY: u32 = 70;
pub const DEFAULT_MAX_PRESENT_FPS: u32 = 0;
/// Stream option requests remembered for a host reject; older ids are forgotten.
const MAX_PENDING_REQUESTS: usize = 16;
/// Adaptive bitrate bounds handed to the session's own controller.
const ABR_MIN_BITRATE: i32 = 1_500_000;
const ABR_MAX_BITRATE: i32 = 100_000_000;

/// ABR bounds for a requested bitrate. Zero leaves the rate adaptive across the
/// default range; a pinned rate (game streaming) becomes the ceiling and the
/// controller may only back off to half of it under congestion, so quality never
/// collapses the way a desktop-tuned controller allows.
pub fn abr_bounds_for(bitrate: u32) -> (i32, i32) {
    if bitrate == 0 {
        return (ABR_MIN_BITRATE, ABR_MAX_BITRATE);
    }
    let ceiling = bitrate.min(i32::MAX as u32) as i32;
    ((ceiling / 2).max(ABR_MIN_BITRATE).min(ceiling), ceiling)
}

pub fn abr_profile_for_route(route: &str) -> ferryx_rd_app::AbrProfile {
    if route == "relay" {
        ferryx_rd_app::AbrProfile::Relay
    } else {
        ferryx_rd_app::AbrProfile::Direct
    }
}

/// Route, host name and the frame channel for one session: the meta emitter shared by
/// the Tauri commands and the bridge's route callback. Everything else it reports comes
/// from [`ViewerShared`], so commands and the pipeline never hold two copies of a value.
pub struct ViewerRuntime {
    route: Mutex<&'static str>,
    host_name: Mutex<String>,
    frames: Channel<Response>,
    shared: ViewerShared,
    mic_reporter: Arc<Mutex<MicReporter>>,
}

impl ViewerRuntime {
    pub fn new(
        initial_route: &'static str,
        frames: Channel<Response>,
        shared: ViewerShared,
    ) -> Self {
        Self {
            route: Mutex::new(initial_route),
            host_name: Mutex::new(String::new()),
            frames,
            shared,
            mic_reporter: Arc::default(),
        }
    }

    /// Where this session's microphone state goes.
    pub fn on_mic_state(&self, listener: impl Fn(RdMicState) + Send + 'static) {
        self.mic_reporter.lock().listen(listener);
    }

    fn report_mic(&self) {
        if let Some(state) = SWITCHBOARD.state(&self.shared.mic) {
            self.mic_reporter.lock().report(state, Instant::now());
        }
    }

    pub fn set_route(&self, route: &'static str) {
        *self.route.lock() = route;
    }

    pub fn build_meta(&self, session: &ClientSession) -> RdSessionMeta {
        let stream_state = session.stream_state().unwrap_or_default();
        let stats = session.session_stats().ok();
        let (scale_permille, requested_codec) = {
            let stream = self.shared.stream.lock();
            (
                stream.scale_permille(),
                Some(wire::codec_label(stream.codec()).to_owned()),
            )
        };
        let (last_w, last_h) = *self.shared.last_frame_size.lock();
        let (width, height, active_display, codec, target_fps) = match stream_state.active.as_ref()
        {
            Some(active) => (
                if last_w > 0 { last_w } else { active.width },
                if last_h > 0 { last_h } else { active.height },
                active.display_index,
                Some(wire::codec_label(active.codec).to_owned()),
                active.fps,
            ),
            None => (
                last_w,
                last_h,
                0,
                requested_codec,
                self.shared.target_fps().min(u32::from(u16::MAX)) as u16,
            ),
        };
        let displays = stream_state
            .displays
            .iter()
            .map(|d| RdDisplayInfo {
                index: d.index,
                name: d.name.clone(),
                width: d.width,
                height: d.height,
                primary: d.primary,
            })
            .collect();
        let rtt_ms = stats
            .as_ref()
            .and_then(|s| s.rtt_smoothed_ms.or(s.rtt_latest_ms));
        let packet_loss_ratio = stats.as_ref().and_then(|s| s.packet_loss_ratio);
        let presented_fps = self
            .shared
            .telemetry
            .lock()
            .snapshot(None, Instant::now())
            .present_fps;
        let audio_muted = self.shared.audio.lock().is_muted();
        let display_modes = stream_state
            .display_modes
            .iter()
            .map(|list| RdDisplayModes {
                display_index: list.display_index,
                custom_allowed: list.custom_allowed,
                changed: list.changed,
                current: list.current.into(),
                modes: list.modes.iter().copied().map(Into::into).collect(),
            })
            .collect();
        let display_mode_error = stream_state
            .display_mode_result
            .filter(|result| result.status != DisplayModeStatus::Applied)
            .map(|result| result.message);
        // The bridge's route only stands in until the session has a path of its own: a direct
        // upgrade leaves a relay bridge in place.
        let (route, route_reason) = match session.stream_path() {
            Some(state) => (
                match state.update.path {
                    StreamPath::Direct => "direct",
                    StreamPath::Relay => "relay",
                },
                Some(state.update.reason),
            ),
            None => (*self.route.lock(), None),
        };
        RdSessionMeta {
            route: route.to_owned(),
            route_reason,
            host_name: self.host_name.lock().clone(),
            displays,
            active_display,
            supports_stream_options: stream_state.host_supports_stream_options,
            width,
            height,
            codec,
            target_fps,
            scale_permille,
            jpeg_quality: self
                .shared
                .jpeg_quality
                .load(Ordering::Relaxed)
                .clamp(30, 95) as u8,
            max_present_fps: self.shared.max_present_fps.load(Ordering::Relaxed),
            fps: presented_fps.round() as u32,
            rtt_ms,
            packet_loss_ratio,
            clipboard_allowed: session.clipboard_allowed().unwrap_or(false),
            input_allowed: !session.input_refused().unwrap_or(false),
            input_unavailable: session
                .session_info()
                .is_ok_and(|info| info.input_unavailable),
            control_owner: session.control_owner().ok().flatten().map(Into::into),
            audio_available: self.shared.audio_available.load(Ordering::Relaxed),
            audio_muted,
            display_modes,
            display_mode_error,
            host_os: session.host_os().map(str::to_owned),
        }
    }

    /// Sends the current meta and returns it, so a command that answers with meta does
    /// not build it twice.
    pub fn emit_meta(&self, session: &ClientSession) -> RdSessionMeta {
        let meta = self.build_meta(session);
        let _ = self
            .frames
            .send(Response::new(wire::encode_meta_message(&meta)));
        meta
    }

    /// Emits a `FRAME_KIND_NOTICE` (`0x09`) payload to the viewer frontend.
    pub fn emit_notice(&self, level: &str, message: &str) {
        emit_notice_on(&self.frames, level, message);
    }

    pub fn frames_channel(&self) -> &Channel<Response> {
        &self.frames
    }
}

pub struct ViewerConfig {
    pub session: ClientSession,
    pub pairing: PairingRecord,
    pub loopback_tcp: u16,
    pub loopback_udp: u16,
    pub runtime: Arc<ViewerRuntime>,
    pub stop: Arc<AtomicBool>,
    /// Called once when the thread ends, so the registry and bridge tear down.
    pub on_exit: Box<dyn FnOnce() + Send>,
}

/// Per-session tuning chosen by the caller.
#[derive(Debug, Clone, Copy, Default)]
pub struct ViewerOptions {
    /// An explicit codec choice; `None` lets the session pick and downgrade on its own.
    pub codec_override: Option<StreamCodecPreference>,
}

/// The last `(width, height)` announced to the renderer for the native surface. A
/// `0x07` message goes out on the first GPU frame and whenever the size changes; a
/// reset (attach, reattach, reconnect, fallback) makes the next frame announce again.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PresentedDims(Option<(u32, u32)>);

impl PresentedDims {
    /// True when `(width, height)` differs from the last announced size.
    pub fn observe(&mut self, width: u32, height: u32) -> bool {
        if self.0 == Some((width, height)) {
            return false;
        }
        self.0 = Some((width, height));
        true
    }

    pub fn reset(&mut self) {
        self.0 = None;
    }

    pub fn last(&self) -> Option<(u32, u32)> {
        self.0
    }
}

/// The attached native presenter and the size last announced for it.
#[derive(Default)]
pub struct SurfaceSlot {
    pub surface: Option<RdNativeSurface>,
    pub presented: PresentedDims,
}

struct FrameQueueSlotState {
    queue: Arc<FrameQueue>,
    config: FrameQueueConfig,
    closed: bool,
}

/// The decode queue, replaceable as a whole. The host restarts frame ids on reconnect
/// and `FrameQueue` rejects any id behind the last one as late, so a reconnect swaps in
/// a fresh queue (same config) and stops the old one, which wakes a parked decoder onto
/// the new queue. `close` is terminal and wakes the decoder for good.
pub struct FrameQueueSlot {
    state: Mutex<FrameQueueSlotState>,
}

impl FrameQueueSlot {
    pub fn new(config: FrameQueueConfig) -> Self {
        Self {
            state: Mutex::new(FrameQueueSlotState {
                queue: Arc::new(FrameQueue::with_config(
                    config,
                    ferryx_rd_app::ReceiverTrace::default(),
                )),
                config,
                closed: false,
            }),
        }
    }

    /// The live queue, or `None` once closed.
    pub fn current(&self) -> Option<Arc<FrameQueue>> {
        let state = self.state.lock();
        (!state.closed).then(|| Arc::clone(&state.queue))
    }

    pub fn config(&self) -> FrameQueueConfig {
        self.state.lock().config
    }

    /// Admits one frame; `Some(true)` asks for a keyframe, `None` means closed. A push
    /// that races a reset lands on the stopped queue and is simply dropped.
    pub fn push(&self, frame: QueuedFrame) -> Option<bool> {
        match self.current()?.push(frame) {
            Ok(request_keyframe) => Some(request_keyframe),
            Err(_) => (!self.state.lock().closed).then_some(false),
        }
    }

    pub fn set_playout_mode(&self, mode: PlayoutMode) {
        let mut state = self.state.lock();
        state.config.playout = mode;
        let _ = state.queue.set_playout_mode(mode);
    }

    /// Resizes for a confirmed stream rate, keeping queued frames and the playout mode.
    pub fn reconfigure_fps(&self, fps: u32) {
        let mut state = self.state.lock();
        state.config = FrameQueueConfig::for_fps(fps, state.config.playout);
        let _ = state.queue.reconfigure(state.config);
    }

    /// Swaps in an empty queue with the current config. False once closed.
    pub fn reset(&self) -> bool {
        let mut state = self.state.lock();
        if state.closed {
            return false;
        }
        let fresh = Arc::new(FrameQueue::with_config(
            state.config,
            ferryx_rd_app::ReceiverTrace::default(),
        ));
        // Replace before stopping: a decoder woken by the stop re-reads the slot.
        let old = std::mem::replace(&mut state.queue, fresh);
        let _ = old.stop();
        true
    }

    pub fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        let _ = state.queue.stop();
    }

    /// Blocks until a frame is due; `None` once closed (or if the queue is poisoned).
    pub fn next_frame(&self) -> Option<(Arc<FrameQueue>, QueuedFrame)> {
        let mut queue = self.current()?;
        loop {
            match queue.recv() {
                Ok(frame) => return Some((queue, frame)),
                Err(_) => {
                    let next = self.current()?;
                    if Arc::ptr_eq(&next, &queue) {
                        return None;
                    }
                    queue = next;
                }
            }
        }
    }
}

/// Pending native Secure Attention (Ctrl+Alt+Del) response waiter.
pub struct SasWaiter {
    request_id: Option<u32>,
    /// Holds a response that raced ahead of `bind_sas_request_id` so it is matched strictly
    /// by id once bound rather than letting a late reply hijack a fresh request.
    buffered: Option<ferryx_rd_proto::SecureAttentionResponse>,
    tx: mpsc::Sender<ferryx_rd_proto::SecureAttentionResult>,
}

struct ClipboardPollerState {
    stopped: bool,
    fast_until: Option<Instant>,
}

/// Controls `ferryx-rd-clipboard` wakeup cadence: normally 500 ms, switching to
/// 75 ms for 600 ms after a copy/cut chord so clipboard changes sync immediately.
pub struct ClipboardPollerControl {
    state: std::sync::Mutex<ClipboardPollerState>,
    cvar: std::sync::Condvar,
}

impl Default for ClipboardPollerControl {
    fn default() -> Self {
        Self {
            state: std::sync::Mutex::new(ClipboardPollerState {
                stopped: false,
                fast_until: None,
            }),
            cvar: std::sync::Condvar::new(),
        }
    }
}

impl ClipboardPollerControl {
    pub fn trigger_fast_poll(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.fast_until = Some(Instant::now() + FAST_CLIPBOARD_POLL_WINDOW);
        self.cvar.notify_all();
    }

    pub fn stop(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.stopped = true;
        self.cvar.notify_all();
    }

    fn wait_next(&self, stop: &AtomicBool) -> bool {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.stopped || stop.load(Ordering::SeqCst) {
            return true;
        }
        let now = Instant::now();
        let timeout = if guard.fast_until.is_some_and(|until| until > now) {
            FAST_CLIPBOARD_POLL_INTERVAL
        } else {
            LOCAL_CLIPBOARD_POLL_INTERVAL
        };
        let (next, _) = self
            .cvar
            .wait_timeout(guard, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        next.stopped || stop.load(Ordering::SeqCst)
    }
}

/// State shared by the receive thread, the decode thread and the session's commands.
#[derive(Clone)]
pub struct ViewerShared {
    pub telemetry: Arc<Mutex<RdTelemetry>>,
    /// Requested scale, viewport, codec and the request-id / reject-fallback state.
    pub stream: Arc<Mutex<StreamController>>,
    pub audio: Arc<Mutex<RdAudioPlayer>>,
    /// The viewer microphone, filled while a session is connected.
    pub mic: Arc<MicPane>,
    pub surface_slot: Arc<Mutex<SurfaceSlot>>,
    pub frame_queue: Arc<FrameQueueSlot>,
    /// Set while connected, so commands can query stats or send control messages.
    pub session_handle: Arc<Mutex<Option<Arc<ClientSession>>>>,
    /// Built lazily on a std thread; clipboard calls block on OS I/O.
    pub clipboard_bridge: Arc<Mutex<Option<RdClipboardBridge>>>,
    /// Wakes `ferryx-rd-clipboard` on shutdown or post-copy fast-poll bursts.
    pub clipboard_poller: Arc<ClipboardPollerControl>,
    /// At most one in-flight Secure Attention (Ctrl+Alt+Del) request waiter.
    pub sas_waiter: Arc<Mutex<Option<SasWaiter>>>,
    /// At most one take or release control request waits for the host's answer.
    control_waiter: Arc<Mutex<Option<mpsc::Sender<ControlMessage>>>>,
    /// The viewing window's refresh rate; changes live with the monitor.
    target_fps: Arc<AtomicU32>,
    /// JPEG quality for the canvas path and the optional presentation cap. A cap of
    /// `0` follows [`Self::target_fps`] instead of a fixed ceiling.
    pub jpeg_quality: Arc<AtomicU32>,
    pub max_present_fps: Arc<AtomicU32>,
    /// True once the host sent PCM, so the meta reports audio as available.
    pub audio_available: Arc<AtomicBool>,
    /// DOM presentation modes use JPEG frames rather than the native surface.
    pub canvas_presentation: Arc<AtomicBool>,
    /// The native surface fills its bounds instead of aspect-fitting the frame.
    pub stretch_presentation: Arc<AtomicBool>,
    pub retry_renderer: Arc<AtomicBool>,
    /// Last decoded frame size, which outruns the control channel's stream state.
    pub last_frame_size: Arc<Mutex<(u32, u32)>>,
    /// Frame id and picture last given to the native surface. The video window hides while
    /// the page covers it, and a host with a still screen may send no further frame.
    #[cfg(not(target_os = "macos"))]
    pub last_picture: Arc<Mutex<Option<(u32, DecodedVideoFrame)>>>,
}

impl ViewerShared {
    pub fn new(rd_session_id: &str, target_fps: u32, playout: PlayoutMode) -> Self {
        let target_fps = target_fps.max(1);
        let mut telemetry = RdTelemetry::new(rd_session_id, target_fps);
        telemetry.set_playout_mode(playout_name(playout));
        Self {
            telemetry: Arc::new(Mutex::new(telemetry)),
            stream: Arc::new(Mutex::new(StreamController::new(
                RdScaleMode::Fit,
                (0, 0),
                StreamCodecPreference::Auto,
            ))),
            audio: Arc::new(Mutex::new(RdAudioPlayer::default())),
            mic: SWITCHBOARD.pane(),
            surface_slot: Arc::new(Mutex::new(SurfaceSlot::default())),
            frame_queue: Arc::new(FrameQueueSlot::new(FrameQueueConfig::for_fps(
                target_fps, playout,
            ))),
            session_handle: Arc::new(Mutex::new(None)),
            clipboard_bridge: Arc::new(Mutex::new(None)),
            clipboard_poller: Arc::new(ClipboardPollerControl::default()),
            sas_waiter: Arc::new(Mutex::new(None)),
            control_waiter: Arc::new(Mutex::new(None)),
            target_fps: Arc::new(AtomicU32::new(target_fps)),
            jpeg_quality: Arc::new(AtomicU32::new(DEFAULT_JPEG_QUALITY)),
            max_present_fps: Arc::new(AtomicU32::new(DEFAULT_MAX_PRESENT_FPS)),
            audio_available: Arc::new(AtomicBool::new(false)),
            canvas_presentation: Arc::new(AtomicBool::new(false)),
            stretch_presentation: Arc::new(AtomicBool::new(false)),
            retry_renderer: Arc::new(AtomicBool::new(false)),
            last_frame_size: Arc::new(Mutex::new((0, 0))),
            #[cfg(not(target_os = "macos"))]
            last_picture: Arc::new(Mutex::new(None)),
        }
    }

    /// Sends the last natively shown picture to the canvas. The lock is held through the
    /// send, so a newer frame on its way to the canvas cannot be overtaken by it.
    #[cfg(not(target_os = "macos"))]
    pub fn send_last_picture(&self, frames: &Channel<Response>) {
        let mut last = self.last_picture.lock();
        let Some((frame_id, picture)) = last.take() else {
            return;
        };
        match ferryx_rd_app::nv12_frame_to_jpeg(
            &picture.frame,
            self.jpeg_quality.load(Ordering::Relaxed).clamp(30, 95) as u8,
        ) {
            Ok(jpeg) => {
                let _ = frames.send(Response::new(wire::encode_video_message(
                    picture.frame.width,
                    picture.frame.height,
                    u64::from(frame_id),
                    &jpeg,
                )));
            }
            Err(error) => {
                tracing::debug!(%error, "remote desktop jpeg encode failed");
            }
        }
    }

    pub fn target_fps(&self) -> u32 {
        self.target_fps.load(Ordering::SeqCst)
    }

    /// The presentation rate: the explicit cap when one is set, else the window's
    /// refresh rate, so a 75 Hz window presents at 75 fps without extra plumbing.
    pub fn present_fps(&self) -> u32 {
        let cap = self.max_present_fps.load(Ordering::Relaxed);
        if cap == 0 {
            self.target_fps()
        } else {
            cap.clamp(1, 240)
        }
    }

    /// Adopts a new window refresh rate as the presentation target. False when the
    /// rate is unchanged, so callers only renegotiate the stream on a real transition.
    pub fn apply_refresh(&self, refresh_hz: u32) -> bool {
        let fps = refresh_hz.max(1);
        if self.target_fps.swap(fps, Ordering::SeqCst) == fps {
            return false;
        }
        self.frame_queue.reconfigure_fps(fps);
        self.telemetry.lock().set_target_fps(fps);
        true
    }

    pub fn set_playout_mode(&self, mode: PlayoutMode) {
        self.frame_queue.set_playout_mode(mode);
        self.telemetry.lock().set_playout_mode(playout_name(mode));
    }

    /// Installs a native presenter; the next presented frame announces its size.
    pub fn attach_surface(&self, surface: RdNativeSurface) {
        let previous = {
            let mut slot = self.surface_slot.lock();
            slot.presented.reset();
            slot.surface.replace(surface)
        };
        // RdNativeSurface drops its GPU handles before its native target; do it
        // outside the lock so a main-thread teardown never waits on the decoder.
        drop(previous);
    }

    /// Removes the native presenter; frames go back to the JPEG channel.
    pub fn detach_surface(&self) {
        let previous = {
            let mut slot = self.surface_slot.lock();
            slot.presented.reset();
            slot.surface.take()
        };
        drop(previous);
        self.telemetry.lock().set_present_backend("canvas2d");
    }

    /// Registers a waiter for an outgoing Secure Attention request, rejecting
    /// concurrent callers while one request is already pending.
    #[allow(clippy::result_unit_err)]
    pub fn begin_sas(&self) -> Result<mpsc::Receiver<ferryx_rd_proto::SecureAttentionResult>, ()> {
        let mut slot = self.sas_waiter.lock();
        if slot.is_some() {
            return Err(());
        }
        let (tx, rx) = mpsc::channel();
        *slot = Some(SasWaiter {
            request_id: None,
            buffered: None,
            tx,
        });
        Ok(rx)
    }

    /// Binds the protocol request id returned by `request_secure_attention`.
    /// Delivers a response buffered before binding only if its id matches `id`.
    pub fn bind_sas_request_id(&self, id: u32) {
        let matched = {
            let mut slot = self.sas_waiter.lock();
            if let Some(waiter) = slot.as_mut() {
                waiter.request_id = Some(id);
                if let Some(response) = waiter.buffered.take() {
                    if response.request_id == id {
                        slot.take().map(|done| (done.tx, response.result))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((tx, result)) = matched {
            let _ = tx.send(result);
        }
    }

    /// Delivers `response.result` when the bound waiter matches `request_id`, or buffers it
    /// while the waiter is waiting for `bind_sas_request_id`.
    pub fn resolve_sas(&self, response: ferryx_rd_proto::SecureAttentionResponse) {
        let waiter = {
            let mut slot = self.sas_waiter.lock();
            match slot.as_mut() {
                Some(waiter) if waiter.request_id == Some(response.request_id) => slot.take(),
                Some(waiter) if waiter.request_id.is_none() => {
                    waiter.buffered = Some(response);
                    None
                }
                _ => None,
            }
        };
        if let Some(waiter) = waiter {
            let _ = waiter.tx.send(response.result);
        }
    }

    /// Clears any pending Secure Attention waiter so its receiver disconnects immediately.
    pub fn clear_sas(&self) {
        let _ = self.sas_waiter.lock().take();
    }

    /// Registers the waiter for a take or release control request; `None` while one is pending.
    pub fn begin_control(&self) -> Option<mpsc::Receiver<ControlMessage>> {
        let mut slot = self.control_waiter.lock();
        if slot.is_some() {
            return None;
        }
        let (tx, rx) = mpsc::channel();
        *slot = Some(tx);
        Some(rx)
    }

    /// Hands the host's answer to the waiting request.
    pub fn resolve_control(&self, response: ControlMessage) {
        if let Some(waiter) = self.control_waiter.lock().take() {
            let _ = waiter.send(response);
        }
    }

    pub fn clear_control(&self) {
        let _ = self.control_waiter.lock().take();
    }

    /// Ends every request still waiting for an answer from a host that is gone.
    fn clear_waiters(&self) {
        self.clear_sas();
        self.clear_control();
    }
}

pub fn playout_name(mode: PlayoutMode) -> &'static str {
    match mode {
        PlayoutMode::Immediate => "immediate",
        PlayoutMode::Adaptive => "adaptive",
        PlayoutMode::LatestWins => "latest_wins",
    }
}

/// How the host should scale its capture relative to the viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RdScaleMode {
    /// Downscale so the stream never exceeds the viewport's physical pixels.
    Fit,
    Native100,
    Scale75,
    Scale50,
}

/// Host capture scale in permille for a viewport given in physical pixels.
pub fn compute_scale_permille(
    host_w: u32,
    host_h: u32,
    viewport_phys_w: u32,
    viewport_phys_h: u32,
    mode: RdScaleMode,
) -> u16 {
    match mode {
        RdScaleMode::Native100 => 1000,
        RdScaleMode::Scale75 => 750,
        RdScaleMode::Scale50 => 500,
        RdScaleMode::Fit => {
            if host_w == 0 || host_h == 0 || viewport_phys_w == 0 || viewport_phys_h == 0 {
                return 1000;
            }
            if host_w <= viewport_phys_w && host_h <= viewport_phys_h {
                return 1000;
            }
            let ratio = (f64::from(viewport_phys_w) / f64::from(host_w))
                .min(f64::from(viewport_phys_h) / f64::from(host_h));
            ((ratio * 1000.0).floor() as u16).clamp(250, 1000)
        }
    }
}

/// Builds stream option requests with monotonic ids, suppresses duplicates, and
/// falls back once to native scale when the host rejects a scaled request.
#[derive(Debug)]
pub struct StreamController {
    next_request_id: u32,
    scale_mode: RdScaleMode,
    viewport: (u32, u32),
    codec: StreamCodecPreference,
    /// Set after a rejected scaled request; cleared when the user picks a new mode.
    native_fallback: bool,
    last_sent: Option<(u16, u16, StreamCodecPreference, u8, u32)>,
    pending: VecDeque<StreamOptionsRequest>,
    /// An explicit scale/bitrate/display from the toolbar, which outranks the mode.
    scale_override: Option<u16>,
    bitrate: u32,
    display_override: Option<u8>,
}

impl StreamController {
    pub fn new(
        scale_mode: RdScaleMode,
        viewport: (u32, u32),
        codec: StreamCodecPreference,
    ) -> Self {
        Self {
            next_request_id: 1,
            scale_mode,
            viewport,
            codec,
            native_fallback: false,
            last_sent: None,
            pending: VecDeque::new(),
            scale_override: None,
            bitrate: 0,
            display_override: None,
        }
    }

    pub fn set_scale_mode(&mut self, mode: RdScaleMode) {
        if mode != self.scale_mode {
            self.scale_mode = mode;
            self.native_fallback = false;
            // An explicit mode choice replaces a pinned scale from the toolbar.
            self.scale_override = None;
        }
    }

    pub fn viewport(&self) -> (u32, u32) {
        self.viewport
    }

    pub fn set_viewport(&mut self, width: u32, height: u32) {
        self.viewport = (width, height);
    }

    pub fn codec(&self) -> StreamCodecPreference {
        self.codec
    }

    pub fn set_codec(&mut self, codec: StreamCodecPreference) {
        self.codec = codec;
    }

    /// The scale last negotiated, for the meta the renderer reads back.
    pub fn scale_permille(&self) -> u16 {
        self.last_sent.map_or(1000, |sent| sent.0)
    }

    /// Pins an explicit host scale, as a toolbar `scalePermille` choice does. It is
    /// reported by the next request and survives until another scale is chosen.
    pub fn set_scale_permille(&mut self, permille: u16) {
        self.native_fallback = false;
        self.scale_override = Some(permille);
    }

    pub fn set_bitrate(&mut self, bitrate: u32) {
        self.bitrate = bitrate;
    }

    pub fn set_display_override(&mut self, display_index: Option<u8>) {
        self.display_override = display_index;
    }

    /// The next request for the current settings, or `None` when it would repeat the
    /// last one sent (unless `force`).
    pub fn next_request(
        &mut self,
        host_w: u32,
        host_h: u32,
        display_index: u8,
        target_fps: u32,
        force: bool,
    ) -> Option<StreamOptionsRequest> {
        let display_index = self.display_override.unwrap_or(display_index);
        let scale_permille = if let Some(permille) = self.scale_override {
            permille
        } else if self.native_fallback {
            1000
        } else {
            let (viewport_w, viewport_h) = self.viewport;
            compute_scale_permille(host_w, host_h, viewport_w, viewport_h, self.scale_mode)
        };
        let fps = stream_fps(target_fps);
        if !force
            && self.last_sent
                == Some((scale_permille, fps, self.codec, display_index, self.bitrate))
        {
            return None;
        }
        Some(self.issue(StreamOptionsRequest {
            request_id: 0,
            scale_permille,
            fps,
            codec: self.codec,
            display_index,
            bitrate: self.bitrate,
        }))
    }

    fn issue(&mut self, mut request: StreamOptionsRequest) -> StreamOptionsRequest {
        request.request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);
        self.last_sent = Some((
            request.scale_permille,
            request.fps,
            request.codec,
            request.display_index,
            request.bitrate,
        ));
        if self.pending.len() >= MAX_PENDING_REQUESTS {
            self.pending.pop_front();
        }
        self.pending.push_back(request);
        request
    }

    /// The single native-scale retry for a rejected scaled request; `None` for an
    /// unknown id, a rejected native request or a second scaled reject.
    pub fn on_reject(&mut self, request_id: u32) -> Option<StreamOptionsRequest> {
        let index = self
            .pending
            .iter()
            .position(|request| request.request_id == request_id)?;
        let rejected = self.pending.remove(index)?;
        if rejected.scale_permille >= 1000 || self.native_fallback {
            return None;
        }
        self.native_fallback = true;
        // The rejected scale came from the toolbar; drop it so the retry sticks.
        self.scale_override = None;
        Some(self.issue(StreamOptionsRequest {
            scale_permille: 1000,
            ..rejected
        }))
    }
}

/// Sends the current stream options when the host supports them. Returns true when a
/// request went out. Blocks briefly on the control socket; call off the async reactor.
pub fn send_stream_options(session: &ClientSession, shared: &ViewerShared, force: bool) -> bool {
    let Ok(state) = session.stream_state() else {
        return false;
    };
    if !state.host_supports_stream_options {
        return false;
    }
    let display_index = state.active.map_or(0, |active| active.display_index);
    let (host_w, host_h) = state
        .displays
        .iter()
        .find(|display| display.index == display_index)
        .map_or((0, 0), |display| (display.width, display.height));
    let request = shared.stream.lock().next_request(
        host_w,
        host_h,
        display_index,
        shared.target_fps(),
        force,
    );
    let Some(request) = request else {
        return false;
    };
    shared
        .telemetry
        .lock()
        .set_scale_permille(request.scale_permille);
    session.request_stream_options(request).is_ok()
}

/// `"hevc" | "h264"`, the telemetry vocabulary.
fn codec_name(codec: CodecKind) -> String {
    format!("{codec:?}").to_ascii_lowercase()
}

/// `"software" | "videotoolbox" | "d3d11va" | "vaapi"`; the variants are
/// feature-gated per platform, so the Debug name avoids a cfg-gated match.
fn accel_name(accel: HardwareAcceleration) -> String {
    format!("{accel:?}").to_ascii_lowercase()
}

fn stream_fps(target_fps: u32) -> u16 {
    target_fps.clamp(1, 1000) as u16
}

fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn status(frames: &Channel<Response>, state: &str, reason: Option<&str>) {
    let _ = frames.send(Response::new(wire::encode_status_message(state, reason)));
}

pub(crate) fn emit_notice_on(frames: &Channel<Response>, level: &str, message: &str) {
    let _ = frames.send(Response::new(wire::encode_notice_message(level, message)));
}

pub(crate) fn clipboard_oversized_notice_message(limit: usize) -> String {
    if limit >= ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize {
        "Clipboard text exceeds the 2 MiB remote desktop limit".to_owned()
    } else {
        "Clipboard text exceeds the 4 KiB remote desktop limit for this host".to_owned()
    }
}

/// Flags crossing between receive, decode and clipboard threads.
struct PipelineSignals {
    /// Codec, size or host session changed: rebuild the decoder from the next keyframe.
    reset_decoder: AtomicBool,
    /// The frame channel is gone; the receive loop ends the session.
    viewer_closed: AtomicBool,
    /// Initial handshake completed and the control channel is active.
    connected: AtomicBool,
    /// Transport reconnect is currently in flight.
    reconnecting: AtomicBool,
}

const LOCAL_CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(500);
const FAST_CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(75);
const FAST_CLIPBOARD_POLL_WINDOW: Duration = Duration::from_millis(600);

enum RemoteClipboardWrite {
    Text(String),
    Image(Vec<u8>),
}

#[derive(Default)]
struct RemoteClipboardWriterState {
    pending: Option<RemoteClipboardWrite>,
    stopped: bool,
}

/// Single-slot coalescing remote clipboard applier so slow OS clipboard subprocesses
/// (e.g. Linux `wl-copy`/`xclip`) never block `ferryx-rd-recv`.
#[derive(Default)]
struct RemoteClipboardWriter {
    state: std::sync::Mutex<RemoteClipboardWriterState>,
    cvar: std::sync::Condvar,
}

impl RemoteClipboardWriter {
    fn push(&self, item: RemoteClipboardWrite) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.stopped {
            guard.pending = Some(item);
            self.cvar.notify_one();
        }
    }

    fn stop(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.stopped = true;
        guard.pending = None;
        self.cvar.notify_all();
    }

    fn take_next(&self) -> Option<RemoteClipboardWrite> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if guard.stopped {
                return None;
            }
            if let Some(item) = guard.pending.take() {
                return Some(item);
            }
            guard = self
                .cvar
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

fn remote_clipboard_writer_loop(
    session: Arc<ClientSession>,
    shared: ViewerShared,
    writer: Arc<RemoteClipboardWriter>,
) {
    while let Some(item) = writer.take_next() {
        let allow = session.clipboard_allowed().unwrap_or(false);
        if !allow {
            continue;
        }
        let mut bridge_guard = shared.clipboard_bridge.lock();
        let bridge = bridge_guard.get_or_insert_with(RdClipboardBridge::new);
        match item {
            RemoteClipboardWrite::Text(text) => bridge.apply_remote_text(&text, allow),
            RemoteClipboardWrite::Image(png) => {
                if let Err(err) = bridge.apply_remote_image(&png, allow) {
                    tracing::debug!(%err, "remote desktop local clipboard image write skipped");
                }
            }
        }
    }
}

/// Reads local clipboard text/image via `RdClipboardBridge` and immediately pushes any
/// new local selection onto the session TCP stream (emitting `FRAME_KIND_NOTICE` if text
/// exceeds the peer's negotiated limit).
pub(crate) fn poll_and_push_local_clipboard(
    session: &ClientSession,
    shared: &ViewerShared,
    frames: &Channel<Response>,
    include_pre_connect: bool,
) {
    if !session.clipboard_allowed().unwrap_or(false) {
        return;
    }
    let chunked = session.supports_clipboard_text_chunk();
    let supports_image = session.supports_clipboard_image();
    let (text_decision, local_image) = {
        let mut guard = shared.clipboard_bridge.lock();
        let bridge = guard.get_or_insert_with(RdClipboardBridge::new);
        bridge.set_chunked_text_supported(chunked);
        let decision = if include_pre_connect {
            bridge.poll_local_text_for_paste(true)
        } else {
            bridge.poll_local_text_decision(true)
        };
        let image = if matches!(decision, ferryx_rd_app::ClipboardDecision::Send(_)) {
            bridge.mark_image_change_count_seen();
            None
        } else if supports_image {
            if include_pre_connect {
                bridge.poll_local_image_for_paste(true)
            } else {
                bridge.poll_local_image(true)
            }
        } else {
            None
        };
        (decision, image)
    };
    match text_decision {
        ferryx_rd_app::ClipboardDecision::Send(text) => {
            if let Err(error) = session.send_clipboard_text(text) {
                if let ferryx_rd_app::SessionError::Oversized { limit, .. } = error {
                    emit_notice_on(frames, "error", &clipboard_oversized_notice_message(limit));
                } else {
                    tracing::debug!(%error, "remote desktop local clipboard push skipped");
                }
            }
        }
        ferryx_rd_app::ClipboardDecision::Oversized => {
            let limit = session.max_clipboard_text_bytes();
            emit_notice_on(frames, "error", &clipboard_oversized_notice_message(limit));
        }
        _ => {}
    }
    if let Some(png) = local_image {
        if let Err(error) = session.send_clipboard_image(&png) {
            tracing::debug!(%error, "remote desktop local clipboard image push skipped");
        }
    }
}

/// Polls the viewer's local clipboard off `ferryx-rd-recv` so blocking OS pasteboard calls
/// (notably `wl-paste` / `xclip` on Linux) never stall UDP video or audio ingress.
fn clipboard_poll_loop(
    session: Arc<ClientSession>,
    shared: ViewerShared,
    signals: Arc<PipelineSignals>,
    frames: Channel<Response>,
    stop: Arc<AtomicBool>,
) {
    while !shared.clipboard_poller.wait_next(&stop) {
        if !signals.connected.load(Ordering::SeqCst)
            || signals.reconnecting.load(Ordering::SeqCst)
            || !session.clipboard_allowed().unwrap_or(false)
        {
            continue;
        }
        poll_and_push_local_clipboard(&session, &shared, &frames, false);
    }
}

/// Runs with the runtime's own shared state (no native surface, default refresh rate).
pub fn run(config: ViewerConfig) {
    let shared = config.runtime.shared.clone();
    run_with(config, shared, ViewerOptions::default());
}

/// The `ferryx-rd-recv` body: spawns `ferryx-rd-decode`, runs the session until it
/// ends or `stop` is set, then closes the queue and joins the decoder before exiting.
pub fn run_with(config: ViewerConfig, shared: ViewerShared, options: ViewerOptions) {
    let ViewerConfig {
        session,
        pairing,
        loopback_tcp,
        loopback_udp,
        runtime,
        stop,
        on_exit,
    } = config;
    let frames = runtime.frames.clone();
    let session = Arc::new(session);
    let codec_policy = Arc::new(Mutex::new(RdCodecPolicy::new(options.codec_override)));
    let signals = Arc::new(PipelineSignals {
        reset_decoder: AtomicBool::new(false),
        viewer_closed: AtomicBool::new(false),
        connected: AtomicBool::new(false),
        reconnecting: AtomicBool::new(false),
    });
    let remote_clipboard_writer = Arc::new(RemoteClipboardWriter::default());
    let remote_clipboard_thread = {
        let session = Arc::clone(&session);
        let shared = shared.clone();
        let writer = Arc::clone(&remote_clipboard_writer);
        std::thread::Builder::new()
            .name("ferryx-rd-clip-write".to_owned())
            .spawn(move || remote_clipboard_writer_loop(session, shared, writer))
            .ok()
    };
    let clipboard_poller = {
        let session = Arc::clone(&session);
        let shared = shared.clone();
        let signals = Arc::clone(&signals);
        let frames = frames.clone();
        let stop = Arc::clone(&stop);
        std::thread::Builder::new()
            .name("ferryx-rd-clipboard".to_owned())
            .spawn(move || clipboard_poll_loop(session, shared, signals, frames, stop))
            .ok()
    };
    let decode = {
        let context = DecodeContext {
            session: Arc::clone(&session),
            frames: frames.clone(),
            shared: shared.clone(),
            signals: Arc::clone(&signals),
            codec_policy: Arc::clone(&codec_policy),
        };
        std::thread::Builder::new()
            .name("ferryx-rd-decode".to_owned())
            .spawn(move || decode_loop(context))
    };
    let reason = match decode {
        Ok(decode) => {
            let reason = run_session(
                &session,
                pairing,
                loopback_tcp,
                loopback_udp,
                &runtime,
                &stop,
                &shared,
                &signals,
                &codec_policy,
                &remote_clipboard_writer,
            );
            shared.frame_queue.close();
            if decode.join().is_err() {
                tracing::warn!("remote desktop decode thread panicked");
            }
            reason
        }
        Err(error) => Some(format!("Remote desktop decoder could not start: {error}")),
    };
    shared.frame_queue.close();
    shared.clipboard_poller.stop();
    remote_clipboard_writer.stop();
    if let Some(handle) = clipboard_poller {
        if handle.join().is_err() {
            tracing::warn!("remote desktop clipboard thread panicked");
        }
    }
    if let Some(handle) = remote_clipboard_thread {
        if handle.join().is_err() {
            tracing::warn!("remote desktop remote clipboard writer thread panicked");
        }
    }
    shared.clear_waiters();
    shared.session_handle.lock().take();
    let _ = session.disconnect();
    shared.audio.lock().stop();
    // The GUI's stderr goes to /dev/null, so the shared private log is the only durable
    // place a viewer-side end reason survives; without it an SSH reconnect loop leaves only
    // the host's "unexpected EOF" and no word on which side gave up or why.
    ferryx_foundation::logging::append_record(&viewer_event_record(
        "rd_viewer_ended",
        &runtime.host_name.lock(),
        reason.as_deref(),
    ));
    status(&frames, "ended", reason.as_deref());
    on_exit();
}

/// One `daemon.log` line for a viewer session event, with its reason when it had one.
fn viewer_event_record(event: &str, host: &str, reason: Option<&str>) -> String {
    let clip = |text: &str| {
        text.chars()
            .take(512)
            .collect::<String>()
            .replace('\n', " ")
    };
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    format!(
        "{event} unix_ms={unix_ms} host={:?} reason={:?}\n",
        clip(host),
        clip(reason.unwrap_or("none")),
    )
}

/// Restarts the decode chain after a host session change: fresh queue (the host
/// restarts frame ids), fresh decoder, fresh codec latch and a size re-announce.
fn restart_pipeline(
    shared: &ViewerShared,
    signals: &PipelineSignals,
    policy: &Mutex<RdCodecPolicy>,
) {
    shared.frame_queue.reset();
    signals.reset_decoder.store(true, Ordering::SeqCst);
    policy.lock().reset_for_reconnect();
    shared.surface_slot.lock().presented.reset();
}

/// True when `next` changes codec or dimensions from `previous`, so the current
/// decoder cannot keep decoding. The first activation of a session (`None`) does
/// not reset because a decoder built from the initial or restart IDR is valid.
fn should_reset_decoder(
    previous: Option<&StreamOptionsActive>,
    next: &StreamOptionsActive,
) -> bool {
    previous.is_some_and(|prev| {
        prev.codec != next.codec || prev.width != next.width || prev.height != next.height
    })
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    session: &Arc<ClientSession>,
    pairing: PairingRecord,
    loopback_tcp: u16,
    loopback_udp: u16,
    runtime: &ViewerRuntime,
    stop: &AtomicBool,
    shared: &ViewerShared,
    signals: &PipelineSignals,
    codec_policy: &Mutex<RdCodecPolicy>,
    remote_clipboard_writer: &RemoteClipboardWriter,
) -> Option<String> {
    let frames = &runtime.frames;
    // Dropped after everything below, also by an unwind.
    let _mic = MicSessionGuard::new(Arc::clone(&shared.mic), Arc::clone(&runtime.mic_reporter));
    status(frames, "connecting", None);
    let ready =
        match session.connect_with_pairing_via(pairing, "127.0.0.1", loopback_tcp, loopback_udp) {
            Ok(ready) => ready,
            Err(error) => return Some(format!("Remote desktop could not connect: {error}")),
        };
    tracing::info!(host = %ready.server.name, "remote desktop session ready");
    *runtime.host_name.lock() = ready.server.name.clone();
    let mut tcp_runtime = match session.spawn_tcp_runtime() {
        Ok(runtime) => runtime,
        Err(error) => return Some(format!("Remote desktop control channel failed: {error}")),
    };
    if let Err(error) = session.set_udp_read_timeout(Some(Duration::from_millis(20))) {
        let _ = tcp_runtime.stop();
        return Some(format!("Remote desktop media channel failed: {error}"));
    }
    // The session drives ABR from authenticated receive ingress; only its bounds are set.
    let (abr_min, abr_max) = abr_bounds_for(0);
    if let Err(error) = session.configure_abr(abr_min, abr_max) {
        tracing::debug!(%error, "remote desktop ABR bounds rejected");
    }
    *shared.session_handle.lock() = Some(Arc::clone(session));
    let playback = shared.audio.lock().playback_queue();
    match RdMicUplink::new(
        Arc::clone(session) as Arc<dyn MicTransport>,
        Arc::new(CpalMicSource),
        playback,
        session.supports_mic_uplink(),
    ) {
        Ok(mic) => shared.mic.install(mic),
        Err(error) => tracing::warn!(%error, "remote desktop microphone unavailable"),
    }
    let initial_codec = codec_policy.lock().initial_preference();
    if initial_codec != StreamCodecPreference::Auto {
        shared.stream.lock().set_codec(initial_codec);
    }
    send_stream_options(session, shared, true);
    let _ = session.send_control(ControlMessage::RequestKeyFrame);
    status(frames, "connected", None);
    signals.connected.store(true, Ordering::SeqCst);
    runtime.emit_meta(session);

    let mut cursor_encoder = RdCursorEncoder::default();
    let mut last_frame_id: Option<u32> = None;
    let mut last_active: Option<StreamOptionsActive> = None;
    let mut last_meta_emit = Instant::now();
    let mut reconnecting = false;
    let mut ended: Option<String> = None;
    // Clipboard and reconnect polls take session locks and clone SessionInfo; once per
    // interval is enough, and media datagrams in between are handled without them.
    const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(5);
    let mut last_housekeeping: Option<Instant> = None;
    let mut stream_path = session.subscribe_stream_path();

    while !stop.load(Ordering::SeqCst) && ended.is_none() {
        if signals.viewer_closed.load(Ordering::SeqCst) {
            ended = Some("The viewer closed".to_owned());
            break;
        }
        let mut meta_dirty = stream_path.has_changed().unwrap_or(false);
        if meta_dirty {
            stream_path.mark_unchanged();
        }
        while let Ok(event) = tcp_runtime.events().try_recv() {
            match event {
                Ok(SessionEvent::StreamConfig(ControlMessage::SessionEnded(_))) => {
                    ended = Some("The host ended the session".to_owned());
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::StreamConfigError(error))) => {
                    if let Some(detail) = error.message.strip_prefix("capture-failed: ") {
                        ended = Some(format_host_capture_error(detail));
                    } else {
                        tracing::warn!(
                            request_id = error.request_id,
                            code = ?error.error_code,
                            message = %error.message,
                            "remote desktop host reported stream config error"
                        );
                    }
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::StreamOptionsActive(active))) => {
                    if should_reset_decoder(last_active.as_ref(), &active) {
                        // Codec or size changed: the next keyframe builds a fresh decoder.
                        signals.reset_decoder.store(true, Ordering::SeqCst);
                    }
                    last_active = Some(active);
                    shared.frame_queue.reconfigure_fps(u32::from(active.fps));
                    meta_dirty = true;
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::StreamConfigReject(reject))) => {
                    let retry = shared.stream.lock().on_reject(reject.request_id);
                    match retry {
                        Some(request) => {
                            tracing::info!(
                                request_id = reject.request_id,
                                reason = ?reject.reason,
                                "remote desktop host rejected scaling; retrying at native scale"
                            );
                            shared.telemetry.lock().set_scale_permille(1000);
                            let _ = session.request_stream_options(request);
                        }
                        None => tracing::debug!(
                            request_id = reject.request_id,
                            reason = ?reject.reason,
                            "remote desktop stream options rejected"
                        ),
                    }
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::DisplayModeResult(result))) => {
                    if result.status != DisplayModeStatus::Applied {
                        tracing::info!(
                            status = ?result.status,
                            message = %result.message,
                            "remote desktop host refused a display mode change"
                        );
                    }
                    meta_dirty = true;
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::DisplayModeList(_))) => {
                    meta_dirty = true;
                }
                Ok(SessionEvent::StreamConfig(
                    ControlMessage::HostDisplayList(_)
                    | ControlMessage::GuestPermissions(_)
                    | ControlMessage::HostPolicy(_)
                    | ControlMessage::InputUnavailable,
                )) => {
                    // Host size is known now, so a Fit scale can be computed.
                    send_stream_options(session, shared, false);
                    meta_dirty = true;
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::SecureAttentionResponse(
                    response,
                ))) => {
                    shared.resolve_sas(response);
                }
                Ok(SessionEvent::StreamConfig(ControlMessage::ControlOwnerChanged(_))) => {
                    meta_dirty = true;
                }
                Ok(SessionEvent::StreamConfig(
                    response @ (ControlMessage::TakeControlResponse(_)
                    | ControlMessage::ReleaseControlResponse(_)),
                )) => {
                    shared.resolve_control(response);
                }
                Ok(SessionEvent::MicStatus(status)) => {
                    shared.mic.with(|mic| mic.on_status(status));
                }
                Ok(SessionEvent::MicStats { stats, latency_us }) => {
                    shared.mic.with(|mic| mic.on_stats(&stats, latency_us));
                }
                Ok(SessionEvent::Clipboard(text)) => {
                    remote_clipboard_writer.push(RemoteClipboardWrite::Text(text.clone()));
                    if frames
                        .send(Response::new(wire::encode_clipboard_message(&text)))
                        .is_err()
                    {
                        ended = Some("The viewer closed".to_owned());
                    }
                }
                Ok(_) => {}
                Err(error) => ended = Some(format!("Remote desktop connection lost: {error}")),
            }
        }
        let housekeeping_due =
            last_housekeeping.is_none_or(|at| at.elapsed() >= HOUSEKEEPING_INTERVAL);
        if housekeeping_due {
            last_housekeeping = Some(Instant::now());
            shared.audio.lock().poll(Instant::now());
            shared.mic.with(|mic| mic.poll(Instant::now()));
            runtime.report_mic();
        }
        let clipboard_image = if housekeeping_due {
            session.take_clipboard_image()
        } else {
            Ok(None)
        };
        if let Ok(Some(png)) = clipboard_image {
            if session.clipboard_allowed().unwrap_or(false) {
                remote_clipboard_writer.push(RemoteClipboardWrite::Image(png.clone()));
                if frames
                    .send(Response::new(wire::encode_clipboard_image_message(&png)))
                    .is_err()
                {
                    ended = Some("The viewer closed".to_owned());
                }
            }
        }
        let now_reconnecting = if housekeeping_due {
            matches!(
                session.session_info().map(|info| info.reconnect),
                Ok(ReconnectState::Reconnecting { .. })
            )
        } else {
            reconnecting
        };
        if now_reconnecting != reconnecting {
            reconnecting = now_reconnecting;
            signals.reconnecting.store(reconnecting, Ordering::SeqCst);
            // A new host session starts without this viewer's grant or switch.
            shared
                .mic
                .with(|mic| mic.reset_link(!reconnecting && session.supports_mic_uplink()));
            if reconnecting {
                shared.clear_waiters();
                // A recovered reconnect never reaches the end record, so a loop of them
                // would otherwise leave no viewer-side trace at all.
                ferryx_foundation::logging::append_record(&viewer_event_record(
                    "rd_viewer_reconnecting",
                    &runtime.host_name.lock(),
                    None,
                ));
            }
            status(
                frames,
                if reconnecting {
                    "reconnecting"
                } else {
                    "connected"
                },
                None,
            );
            restart_pipeline(shared, signals, codec_policy);
            cursor_encoder.reset();
            last_frame_id = None;
            last_active = None;
            if !reconnecting {
                // A new host session starts from its defaults; restate ours.
                send_stream_options(session, shared, true);
                let _ = session.send_control(ControlMessage::RequestKeyFrame);
                meta_dirty = true;
            }
        }
        if meta_dirty || last_meta_emit.elapsed() >= Duration::from_secs(2) {
            runtime.emit_meta(session);
            last_meta_emit = Instant::now();
        }

        match session.receive_udp_event() {
            Ok(SessionEvent::Frame(frame)) => {
                let id = frame.header.frame_id;
                let advance = last_frame_id.map(|last| id.wrapping_sub(last));
                if advance.is_none_or(|advance| advance != 0 && advance < (1 << 31)) {
                    if let Some(gap) = advance.filter(|advance| *advance > 1) {
                        shared.telemetry.lock().record_dropped(u64::from(gap - 1));
                    }
                    last_frame_id = Some(id);
                }
                match shared.frame_queue.push((frame, Instant::now())) {
                    Some(true) => {
                        let _ = session.send_control(ControlMessage::RequestKeyFrame);
                    }
                    Some(false) => {}
                    None => break,
                }
            }
            Ok(SessionEvent::Audio(pcm)) => {
                let (active, underruns, drops, webview_plays) = {
                    let mut audio = shared.audio.lock();
                    audio.push_pcm(&pcm);
                    let (active, underruns, drops) = audio.stats();
                    let webview_plays = !audio.owns_playback() && !audio.is_muted();
                    (active, underruns, drops, webview_plays)
                };
                shared
                    .telemetry
                    .lock()
                    .set_audio_stats(active, underruns, drops);
                if !shared.audio_available.swap(true, Ordering::Relaxed) {
                    runtime.emit_meta(session);
                }
                // The local sink owns playback, also while it reopens a lost device; a
                // headless host has no sink, so the same PCM rides the frame channel to the
                // WebView.
                if webview_plays && !pcm.is_empty() {
                    let message = wire::encode_audio_message(
                        wire::AUDIO_SAMPLE_RATE,
                        wire::AUDIO_CHANNELS,
                        &pcm,
                    );
                    if frames.send(Response::new(message)).is_err() {
                        ended = Some("The viewer closed".to_owned());
                    }
                }
            }
            Ok(SessionEvent::Cursor(cursor)) => {
                let message =
                    cursor_encoder.encode(&cursor, |id| session.cursor_shape(id).ok().flatten());
                if frames.send(Response::new(message)).is_err() {
                    ended = Some("The viewer closed".to_owned());
                }
            }
            Ok(_) => {}
            Err(ferryx_rd_app::SessionError::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => {}
            // One replayed or forged datagram is dropped; it never ends the stream.
            Err(error) if ferryx_rd_app::is_rejected_datagram(&error) => {}
            Err(error) => {
                if reconnecting || ferryx_rd_app::should_reconnect(&error) {
                    // The TCP runtime owns recovery; wait for it instead of failing.
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                ended = Some(format!("Remote desktop media failed: {error}"));
            }
        }
    }
    shared.clear_waiters();
    let _ = tcp_runtime.stop();
    ended
}

struct DecodeContext {
    session: Arc<ClientSession>,
    frames: Channel<Response>,
    shared: ViewerShared,
    signals: Arc<PipelineSignals>,
    codec_policy: Arc<Mutex<RdCodecPolicy>>,
}

enum Presented {
    /// Drawn natively on the `wgpu` surface.
    Yes,
    ChannelClosed,
}

/// 1-slot latest-frame-wins handoff between `decode_loop` and the asynchronous Canvas2D
/// JPEG encoder worker. Overwriting the slot drops any unstarted stale frame so `decode_loop`
/// never stalls on CPU JPEG encoding and never triggers `FrameQueue` overload IDR storms.
struct LatestSlot<T> {
    state: std::sync::Mutex<(Option<T>, bool)>,
    ready: std::sync::Condvar,
}

impl<T> LatestSlot<T> {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((None, false)),
            ready: std::sync::Condvar::new(),
        }
    }

    /// Stores `item`, replacing any unconsumed prior item. Returns `true` when an older
    /// unstarted item was replaced, or `false` when the slot was empty or already closed.
    fn push(&self, item: T) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.1 {
            return false;
        }
        let replaced = guard.0.replace(item).is_some();
        self.ready.notify_one();
        replaced
    }

    /// Blocks until an item is available or the slot is closed.
    fn take(&self) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = guard.0.take() {
                return Some(item);
            }
            if guard.1 {
                return None;
            }
            guard = self.ready.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Marks the slot closed, drops any pending frame, and wakes waiting workers.
    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = None;
        guard.1 = true;
        self.ready.notify_all();
    }
}

struct JpegEncodeJob {
    frame_id: u32,
    picture: DecodedVideoFrame,
    decode_us: u64,
    received: Instant,
    decode_started: Instant,
    present_started: Instant,
}

/// Counts the frame as presented and reports how long this viewer held it.
fn report_presented(
    session: &ClientSession,
    frame_id: u32,
    received: Instant,
    decode_started: Instant,
    present_started: Instant,
    presented: Instant,
) {
    let _ = session.frame_presented(frame_id);
    let _ = session.viewer_timing(ViewerTimingReport {
        frame_id: u64::from(frame_id),
        decode_wait_us: micros(decode_started.saturating_duration_since(received)),
        presentation_hold_us: micros(presented.saturating_duration_since(present_started)),
    });
}

fn spawn_jpeg_worker(
    session: Arc<ClientSession>,
    frames: Channel<Response>,
    shared: ViewerShared,
    signals: Arc<PipelineSignals>,
) -> Option<(Arc<LatestSlot<JpegEncodeJob>>, std::thread::JoinHandle<()>)> {
    let slot = Arc::new(LatestSlot::<JpegEncodeJob>::new());
    let worker_slot = Arc::clone(&slot);
    match std::thread::Builder::new()
        .name("ferryx-rd-jpeg".to_owned())
        .spawn(move || {
            let mut last_jpeg: Option<Instant> = None;
            let mut jpeg_rgb_scratch: Vec<u8> = Vec::new();
            let mut jpeg_out: Vec<u8> = Vec::new();
            while let Some(job) = worker_slot.take() {
                if signals.viewer_closed.load(Ordering::SeqCst) {
                    break;
                }
                // JPEG pacing follows the window's live refresh rate.
                let jpeg_interval = Duration::from_secs(1) / shared.present_fps();
                if last_jpeg.is_some_and(|at| at.elapsed() < jpeg_interval) {
                    continue;
                }
                let quality = shared.jpeg_quality.load(Ordering::Relaxed).clamp(30, 95) as u8;
                match ferryx_rd_app::nv12_frame_to_jpeg_into(
                    &job.picture.frame,
                    quality,
                    &mut jpeg_rgb_scratch,
                    &mut jpeg_out,
                ) {
                    Ok(()) => {
                        let message = wire::encode_video_message(
                            job.picture.frame.width,
                            job.picture.frame.height,
                            u64::from(job.frame_id),
                            &jpeg_out,
                        );
                        if frames.send(Response::new(message)).is_err() {
                            signals.viewer_closed.store(true, Ordering::SeqCst);
                            break;
                        }
                        let now = Instant::now();
                        last_jpeg = Some(now);
                        shared.telemetry.lock().record_frame_at(
                            job.decode_us,
                            micros(now.saturating_duration_since(job.present_started)),
                            micros(now.saturating_duration_since(job.received)),
                            job.picture.frame.width,
                            job.picture.frame.height,
                            now,
                        );
                        report_presented(
                            &session,
                            job.frame_id,
                            job.received,
                            job.decode_started,
                            job.present_started,
                            now,
                        );
                    }
                    Err(error) => {
                        tracing::debug!(%error, "remote desktop jpeg encode failed");
                    }
                }
            }
        }) {
        Ok(handle) => Some((slot, handle)),
        Err(error) => {
            tracing::warn!(%error, "failed to spawn remote desktop jpeg worker thread");
            None
        }
    }
}

enum NativeOutcome {
    NotAttached,
    Presented(Option<(u32, u32)>),
    Failed,
}

/// Drops dependents of a failed decode and asks for a keyframe when none is queued.
fn recover(session: &ClientSession, queue: &FrameQueue) {
    if !matches!(queue.decode_failed(), Ok(false)) {
        let _ = session.send_control(ControlMessage::RequestKeyFrame);
    }
}

fn present_native_ref(shared: &ViewerShared, picture: &Nv12FrameRef<'_>) -> NativeOutcome {
    let (outcome, failed) = {
        let mut guard = shared.surface_slot.lock();
        let slot = &mut *guard;
        let Some(surface) = slot.surface.as_mut() else {
            return NativeOutcome::NotAttached;
        };
        surface.set_stretch(shared.stretch_presentation.load(Ordering::Relaxed));
        match surface.present_nv12_ref(picture) {
            Ok((width, height)) => {
                let announce = slot.presented.observe(width, height);
                (
                    NativeOutcome::Presented(announce.then_some((width, height))),
                    None,
                )
            }
            Err(error) => {
                tracing::warn!(%error, "remote desktop native surface failed; using canvas");
                slot.presented.reset();
                (NativeOutcome::Failed, slot.surface.take())
            }
        }
    };
    drop(failed);
    outcome
}

fn decode_loop(context: DecodeContext) {
    let DecodeContext {
        session,
        frames,
        shared,
        signals,
        codec_policy,
    } = context;
    let mut decoder: Option<(CodecKind, HevcDecoder)> = None;
    let mut reported_backend: Option<(CodecKind, HardwareAcceleration)> = None;
    let mut announced_ready = false;
    let mut native_backend = false;
    let mut jpeg_worker: Option<(Arc<LatestSlot<JpegEncodeJob>>, std::thread::JoinHandle<()>)> =
        None;

    while let Some((queue, (frame, received))) = shared.frame_queue.next_frame() {
        if signals.viewer_closed.load(Ordering::SeqCst) {
            break;
        }
        if signals.reset_decoder.swap(false, Ordering::SeqCst)
            || shared.retry_renderer.swap(false, Ordering::SeqCst)
        {
            decoder = None;
        }
        let codec_changed = frame.header.is_key_frame
            && decoder.as_ref().is_some_and(|(kind, _)| {
                detect_codec(&frame.data).is_ok_and(|detected| detected != *kind)
            });
        if decoder.is_none() || codec_changed {
            match HevcDecoder::from_keyframe_auto(&frame.data) {
                Ok(built) => decoder = Some(built),
                Err(_) => {
                    recover(&session, &queue);
                    continue;
                }
            }
        }
        let Some((codec, dec)) = decoder.as_mut() else {
            continue;
        };
        let codec = *codec;
        let decode_started = Instant::now();
        let mut last_size: Option<(u32, u32)> = None;
        let mut present_started: Option<Instant> = None;
        let mut last_presented: Option<Presented> = None;
        let mut fallback_picture: Option<DecodedVideoFrame> = None;
        let frame_id = frame.header.frame_id;
        let decode_result =
            dec.decode_with_color_ref(&frame.data, i64::from(frame.timestamp_ms), |picture| {
                last_size = Some((picture.width, picture.height));
                let p_started = Instant::now();
                present_started = Some(p_started);
                let mut presented = None;
                match if shared.canvas_presentation.load(Ordering::SeqCst) {
                    NativeOutcome::NotAttached
                } else {
                    present_native_ref(&shared, &picture)
                } {
                    NativeOutcome::Presented(announce) => {
                        if !native_backend {
                            native_backend = true;
                            shared.telemetry.lock().set_present_backend("wgpu");
                        }
                        presented = Some(match announce {
                            Some((width, height)) => {
                                let message = wire::encode_native_presented_frame(width, height);
                                if frames.send(Response::new(message)).is_err() {
                                    Presented::ChannelClosed
                                } else {
                                    Presented::Yes
                                }
                            }
                            None => Presented::Yes,
                        });
                    }
                    NativeOutcome::Failed => {
                        native_backend = false;
                        shared.telemetry.lock().set_present_backend("canvas2d");
                    }
                    NativeOutcome::NotAttached => {
                        if native_backend {
                            native_backend = false;
                            shared.telemetry.lock().set_present_backend("canvas2d");
                        }
                    }
                }
                if presented.is_none() {
                    #[cfg(not(target_os = "macos"))]
                    // This frame goes to the canvas, so the older picture must not follow it.
                    shared.last_picture.lock().take();
                    fallback_picture = Some(picture.to_owned_frame());
                } else {
                    fallback_picture = None;
                }
                #[cfg(not(target_os = "macos"))]
                if native_backend && !matches!(presented, Some(Presented::ChannelClosed)) {
                    {
                        let mut guard = shared.last_picture.lock();
                        if let Some((saved_id, saved_pic)) = guard.as_mut() {
                            picture.copy_into(saved_pic);
                            *saved_id = frame_id;
                        } else {
                            *guard = Some((frame_id, picture.to_owned_frame()));
                        }
                    }
                    // The canvas took over during this frame and found only the one before.
                    if shared.canvas_presentation.load(Ordering::SeqCst) {
                        shared.send_last_picture(&frames);
                    }
                }
                last_presented = presented;
            });
        let accel = match decode_result {
            Ok(_) => dec.acceleration(),
            Err(error) => {
                tracing::debug!(%error, "remote desktop decode failed");
                decoder = None;
                recover(&session, &queue);
                continue;
            }
        };
        let decode_us = micros(decode_started.elapsed());
        let Some((pic_width, pic_height)) = last_size else {
            continue;
        };
        *shared.last_frame_size.lock() = (pic_width, pic_height);
        if reported_backend != Some((codec, accel)) {
            reported_backend = Some((codec, accel));
            let accel = accel_name(accel);
            let _ = session.set_decoder_backend(accel.clone());
            shared
                .telemetry
                .lock()
                .set_codec_and_accel(&codec_name(codec), &accel);
        }
        let action = codec_policy.lock().observe_decoded(codec, accel);
        if action == CodecAction::DowngradeToH264 {
            let downgrade = {
                let mut stream = shared.stream.lock();
                let auto = stream.codec() == StreamCodecPreference::Auto;
                if auto {
                    stream.set_codec(StreamCodecPreference::H264);
                }
                auto
            };
            if downgrade {
                send_stream_options(&session, &shared, false);
            }
        }
        if !announced_ready {
            announced_ready = true;
            session.video_ready();
        }
        let present_started = present_started.unwrap_or(decode_started);
        match last_presented {
            Some(Presented::Yes) => {
                let now = Instant::now();
                shared.telemetry.lock().record_frame_at(
                    decode_us,
                    micros(now.saturating_duration_since(present_started)),
                    micros(now.saturating_duration_since(received)),
                    pic_width,
                    pic_height,
                    now,
                );
                report_presented(
                    &session,
                    frame_id,
                    received,
                    decode_started,
                    present_started,
                    now,
                );
            }
            Some(Presented::ChannelClosed) => {
                signals.viewer_closed.store(true, Ordering::SeqCst);
                break;
            }
            None => {
                if signals.viewer_closed.load(Ordering::SeqCst) {
                    break;
                }
                if let Some(picture) = fallback_picture {
                    if jpeg_worker.is_none() {
                        jpeg_worker = spawn_jpeg_worker(
                            Arc::clone(&session),
                            frames.clone(),
                            shared.clone(),
                            Arc::clone(&signals),
                        );
                    }
                    if let Some((slot, _)) = &jpeg_worker {
                        slot.push(JpegEncodeJob {
                            frame_id,
                            picture,
                            decode_us,
                            received,
                            decode_started,
                            present_started,
                        });
                    }
                }
            }
        }
    }
    if let Some((slot, handle)) = jpeg_worker.take() {
        slot.close();
        if handle.join().is_err() {
            tracing::warn!("remote desktop jpeg worker thread panicked");
        }
    }
}

/// Formats a host-reported fatal capture error into an actionable viewer message.
fn format_host_capture_error(detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    if lower.contains("screen recording") || lower.contains("permission") {
        "Screen Recording permission is not granted to Ferryx on the host".to_owned()
    } else if lower.contains("display session is unavailable") {
        "The host's Ferryx daemon lost its macOS GUI display session; restart Ferryx on the host"
            .to_owned()
    } else if lower.contains("no display is available") {
        "No active display is available on the host (display asleep or lid closed)".to_owned()
    } else {
        format!("Host screen capture failed: {detail}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_event_record_is_one_parseable_line() {
        let record = viewer_event_record("rd_viewer_ended", "Pro", Some("lost:\nEOF"));
        assert!(record.starts_with("rd_viewer_ended unix_ms="));
        assert!(record.ends_with("host=\"Pro\" reason=\"lost: EOF\"\n"));
        assert_eq!(record.matches('\n').count(), 1);
        let none = viewer_event_record("rd_viewer_reconnecting", "Pro", None);
        assert!(none.ends_with("reason=\"none\"\n"));
    }

    fn frame(id: u32, key: bool) -> QueuedFrame {
        (
            ferryx_rd_app::AssembledFrame {
                header: ferryx_rd_proto::FrameHeader {
                    frame_id: id,
                    width: 2,
                    height: 2,
                    is_key_frame: key,
                    screen_idle: false,
                    total_chunks: 1,
                    total_size: 1,
                },
                data: vec![1],
                timestamp_ms: id,
            },
            Instant::now(),
        )
    }

    #[test]
    fn presented_frame_reports_its_decode_wait_and_presentation_hold() {
        let mut config = ferryx_rd_app::SessionConfig::direct("127.0.0.1", "test");
        config.pairing_store_path = Some("unused-pairings.json".into());
        let session = ClientSession::new(config).unwrap();
        let received = Instant::now();
        let at = |ms: u64| received + Duration::from_millis(ms);
        report_presented(&session, 7, received, at(20), at(25), at(33));
        let snapshot = session.receiver_snapshot().unwrap();
        assert_eq!(snapshot.viewer_decode_wait_us.unwrap().max_us, 20_000);
        assert_eq!(snapshot.viewer_presentation_hold_us.unwrap().max_us, 8_000);
    }

    fn next_id(slot: &FrameQueueSlot) -> u32 {
        let (_, (frame, _)) = slot.next_frame().expect("a queued frame");
        frame.header.frame_id
    }

    #[test]
    fn queue_slot_reconfigures_playout_and_survives_reconnect_reset() {
        let slot = FrameQueueSlot::new(FrameQueueConfig::for_fps(75, PlayoutMode::Immediate));
        assert_eq!(slot.push(frame(0, true)), Some(false));
        assert_eq!(next_id(&slot), 0);

        slot.set_playout_mode(PlayoutMode::Adaptive);
        assert_eq!(slot.config().playout, PlayoutMode::Adaptive);
        let live = slot.current().unwrap();
        assert_eq!(live.config().unwrap().playout, PlayoutMode::Adaptive);

        slot.set_playout_mode(PlayoutMode::LatestWins);
        slot.reconfigure_fps(240);
        let config = live.config().unwrap();
        assert_eq!(config.playout, PlayoutMode::LatestWins);
        assert_eq!(config.frame_interval, Duration::from_secs(1) / 240);
        // Latest-wins skips the stale P frame up to the newest keyframe.
        for (id, key) in [(1, false), (2, true), (3, false)] {
            assert_eq!(slot.push(frame(id, key)), Some(false));
        }
        assert_eq!(next_id(&slot), 2);
        assert_eq!(next_id(&slot), 3);

        // A reconnected host restarts its ids; the old queue would call them late.
        assert!(!live.push(frame(1, true)).unwrap());
        assert!(live.recv_timeout(Duration::ZERO).is_err());
        assert!(slot.reset());
        assert!(live.push(frame(4, false)).is_err(), "old queue is stopped");
        assert_eq!(slot.push(frame(1, true)), Some(false));
        assert_eq!(next_id(&slot), 1);
        assert_eq!(slot.config().playout, PlayoutMode::LatestWins);
    }

    #[test]
    fn closing_unblocks_an_idle_decoder_within_200ms() {
        let slot = Arc::new(FrameQueueSlot::new(FrameQueueConfig::for_fps(
            75,
            PlayoutMode::Immediate,
        )));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let decoder = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || {
                entered_tx.send(()).unwrap();
                done_tx.send(slot.next_frame().is_none()).unwrap();
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        slot.close();
        assert_eq!(done_rx.recv_timeout(Duration::from_millis(200)), Ok(true));
        decoder.join().unwrap();
        assert!(slot.current().is_none());
        assert_eq!(slot.push(frame(0, true)), None);
        assert!(!slot.reset(), "a closed slot stays closed");
        assert!(slot.next_frame().is_none());
    }

    #[test]
    fn reset_moves_a_parked_decoder_onto_the_fresh_queue() {
        let slot = Arc::new(FrameQueueSlot::new(FrameQueueConfig::for_fps(
            75,
            PlayoutMode::Immediate,
        )));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let decoder = {
            let slot = Arc::clone(&slot);
            std::thread::spawn(move || {
                entered_tx.send(()).unwrap();
                let id = slot.next_frame().map(|(_, frame)| frame.0.header.frame_id);
                done_tx.send(id).unwrap();
            })
        };
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(slot.reset());
        assert_eq!(slot.push(frame(7, true)), Some(false));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(2)), Ok(Some(7)));
        decoder.join().unwrap();
        slot.close();
    }

    #[test]
    fn native_presented_size_is_announced_on_first_frame_change_and_reattach() {
        let mut slot = SurfaceSlot::default();
        assert_eq!(slot.presented.last(), None);
        assert!(slot.presented.observe(1920, 1080));
        assert!(
            !slot.presented.observe(1920, 1080),
            "same size is suppressed"
        );
        assert!(
            slot.presented.observe(1280, 720),
            "a live rescale announces"
        );
        assert!(!slot.presented.observe(1280, 720));
        // Reattach / reconnect reset the latch, so the same size announces again.
        slot.presented.reset();
        assert!(slot.presented.observe(1280, 720));
        assert_eq!(slot.presented.last(), Some((1280, 720)));
        assert!(slot.surface.is_none());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_last_native_picture_reaches_the_canvas_once() {
        let (sent, received) = mpsc::channel();
        let frames = Channel::<Response>::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Raw(bytes) = body {
                sent.send(bytes).unwrap();
            }
            Ok(())
        });
        let shared = ViewerShared::new("s", 60, PlayoutMode::Immediate);
        *shared.last_picture.lock() = Some((
            7,
            DecodedVideoFrame {
                frame: ferryx_rd_decode::Nv12Frame {
                    width: 16,
                    height: 16,
                    y_stride: 16,
                    uv_stride: 16,
                    y_plane: vec![128; 256],
                    uv_plane: vec![128; 128],
                    timestamp_ms: 0,
                },
                color: Default::default(),
            },
        ));
        shared.send_last_picture(&frames);
        let message = received
            .try_recv()
            .expect("the canvas gets the shown picture");
        let header = wire::encode_video_message(16, 16, 7, &[]);
        assert!(message.starts_with(&header) && message.len() > header.len());
        shared.send_last_picture(&frames);
        assert!(received.try_recv().is_err(), "a picture is sent only once");
    }

    #[test]
    fn telemetry_names_match_the_stats_vocabulary() {
        assert_eq!(codec_name(CodecKind::Hevc), "hevc");
        assert_eq!(codec_name(CodecKind::H264), "h264");
        assert_eq!(accel_name(HardwareAcceleration::Software), "software");
        assert_eq!(playout_name(PlayoutMode::LatestWins), "latest_wins");
        assert_eq!(stream_fps(75), 75);
        assert_eq!(stream_fps(0), 1);
    }

    #[test]
    fn pinned_bitrate_bounds_abr_to_half_of_the_ceiling() {
        assert_eq!(abr_bounds_for(0), (ABR_MIN_BITRATE, ABR_MAX_BITRATE));
        assert_eq!(abr_bounds_for(50_000_000), (25_000_000, 50_000_000));
        // A low ceiling keeps the global floor without inverting the bounds.
        assert_eq!(abr_bounds_for(2_000_000), (ABR_MIN_BITRATE, 2_000_000));
        assert_eq!(abr_bounds_for(1_000_000), (1_000_000, 1_000_000));
        assert_eq!(abr_bounds_for(u32::MAX), (i32::MAX / 2, i32::MAX));
    }

    #[test]
    fn route_selects_expected_abr_profile() {
        assert_eq!(
            abr_profile_for_route("relay"),
            ferryx_rd_app::AbrProfile::Relay
        );
        assert_eq!(
            abr_profile_for_route("direct"),
            ferryx_rd_app::AbrProfile::Direct
        );
        assert_eq!(
            abr_profile_for_route("ssh"),
            ferryx_rd_app::AbrProfile::Direct
        );
    }

    #[test]
    fn scale_permille_follows_mode_and_fits_the_viewport() {
        assert_eq!(
            compute_scale_permille(5120, 2880, 1920, 1080, RdScaleMode::Fit),
            375
        );
        assert_eq!(
            compute_scale_permille(1920, 1080, 2560, 1440, RdScaleMode::Fit),
            1000
        );
        assert_eq!(
            compute_scale_permille(0, 0, 1920, 1080, RdScaleMode::Fit),
            1000
        );
        assert_eq!(
            compute_scale_permille(1920, 1080, 0, 0, RdScaleMode::Fit),
            1000
        );
        // A tiny viewport is clamped to the host's lower bound.
        assert_eq!(
            compute_scale_permille(7680, 4320, 640, 360, RdScaleMode::Fit),
            250
        );
        assert_eq!(
            compute_scale_permille(5120, 2880, 1920, 1080, RdScaleMode::Scale75),
            750
        );
        assert_eq!(
            compute_scale_permille(5120, 2880, 1920, 1080, RdScaleMode::Scale50),
            500
        );
        assert_eq!(
            compute_scale_permille(5120, 2880, 1920, 1080, RdScaleMode::Native100),
            1000
        );
        let modes: Vec<RdScaleMode> = serde_json::from_value(serde_json::json!([
            "fit",
            "native100",
            "scale75",
            "scale50"
        ]))
        .unwrap();
        assert_eq!(
            modes,
            [
                RdScaleMode::Fit,
                RdScaleMode::Native100,
                RdScaleMode::Scale75,
                RdScaleMode::Scale50
            ]
        );
    }

    #[test]
    fn a_rejected_scaled_request_retries_once_at_native_scale() {
        let mut stream = StreamController::new(
            RdScaleMode::Scale50,
            (1920, 1080),
            StreamCodecPreference::Auto,
        );
        let first = stream.next_request(3840, 2160, 0, 75, true).unwrap();
        assert_eq!(first.scale_permille, 500);
        let retry = stream
            .on_reject(first.request_id)
            .expect("one native retry");
        assert_eq!(retry.scale_permille, 1000);
        assert!(retry.request_id > first.request_id);
        assert_eq!((retry.fps, retry.codec), (first.fps, first.codec));
        // The native request is rejected too: no further retry, no loop.
        assert_eq!(stream.on_reject(retry.request_id), None);
        assert_eq!(stream.on_reject(retry.request_id), None);
        assert_eq!(stream.on_reject(9999), None, "unknown ids are ignored");
        // The fallback sticks until the user picks another mode.
        let next = stream.next_request(3840, 2160, 0, 75, true).unwrap();
        assert_eq!(next.scale_permille, 1000);
        assert_eq!(stream.on_reject(next.request_id), None);
        stream.set_scale_mode(RdScaleMode::Scale75);
        assert_eq!(
            stream
                .next_request(3840, 2160, 0, 75, false)
                .unwrap()
                .scale_permille,
            750
        );
    }

    #[test]
    fn unchanged_options_are_not_resent_unless_forced() {
        let mut stream =
            StreamController::new(RdScaleMode::Fit, (1920, 1080), StreamCodecPreference::Auto);
        let first = stream.next_request(3840, 2160, 0, 60, false).unwrap();
        assert_eq!(first.scale_permille, 500);
        assert_eq!(stream.next_request(3840, 2160, 0, 60, false), None);
        let forced = stream.next_request(3840, 2160, 0, 60, true).unwrap();
        assert_eq!(forced.request_id, first.request_id + 1);
        stream.set_viewport(3840, 2160);
        assert_eq!(
            stream
                .next_request(3840, 2160, 0, 60, false)
                .unwrap()
                .scale_permille,
            1000
        );
    }

    #[test]
    fn refresh_change_reconfigures_the_queue_and_requests_the_new_rate() {
        let shared = ViewerShared::new("s", 60, PlayoutMode::Immediate);
        assert_eq!(shared.target_fps(), 60);
        let at_60 = shared
            .stream
            .lock()
            .next_request(1920, 1080, 0, shared.target_fps(), true)
            .unwrap();
        assert_eq!(at_60.fps, 60);

        assert!(shared.apply_refresh(75));
        assert!(
            !shared.apply_refresh(75),
            "an unchanged rate is not a transition"
        );
        assert_eq!(shared.target_fps(), 75);
        let interval = shared.frame_queue.config().frame_interval;
        assert_eq!(interval.as_micros(), 13_333);
        assert_eq!(
            shared
                .frame_queue
                .current()
                .unwrap()
                .config()
                .unwrap()
                .frame_interval,
            interval
        );
        assert_eq!(
            shared
                .telemetry
                .lock()
                .snapshot(None, Instant::now())
                .target_fps,
            75
        );
        let at_75 = shared
            .stream
            .lock()
            .next_request(1920, 1080, 0, shared.target_fps(), false)
            .expect("a new rate is a new request");
        assert_eq!(at_75.fps, 75);
        assert!(at_75.request_id > at_60.request_id);
    }

    #[test]
    fn stream_options_active_only_resets_decoder_when_codec_or_size_changes() {
        let base = StreamOptionsActive {
            request_id: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: StreamCodecPreference::Hevc,
            display_index: 0,
            bitrate: 10_000_000,
        };
        assert!(!should_reset_decoder(None, &base));

        let same_codec_and_size = StreamOptionsActive {
            request_id: 2,
            fps: 120,
            display_index: 1,
            bitrate: 20_000_000,
            ..base
        };
        assert!(!should_reset_decoder(Some(&base), &same_codec_and_size));

        let codec_changed = StreamOptionsActive {
            codec: StreamCodecPreference::H264,
            ..base
        };
        assert!(should_reset_decoder(Some(&base), &codec_changed));

        let width_changed = StreamOptionsActive {
            width: 2560,
            ..base
        };
        assert!(should_reset_decoder(Some(&base), &width_changed));

        let height_changed = StreamOptionsActive {
            height: 1440,
            ..base
        };
        assert!(should_reset_decoder(Some(&base), &height_changed));
    }

    #[test]
    fn sas_waiter_handles_bound_prebind_mismatch_concurrency_and_clear() {
        let shared = ViewerShared::new("sas-test", 60, PlayoutMode::Immediate);

        let rx = shared.begin_sas().expect("first waiter registers");
        assert!(shared.begin_sas().is_err(), "concurrent waiter rejected");
        shared.bind_sas_request_id(7);
        shared.resolve_sas(ferryx_rd_proto::SecureAttentionResponse {
            request_id: 99,
            result: ferryx_rd_proto::SecureAttentionResult::Failed,
        });
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        shared.resolve_sas(ferryx_rd_proto::SecureAttentionResponse {
            request_id: 7,
            result: ferryx_rd_proto::SecureAttentionResult::Accepted,
        });
        assert_eq!(
            rx.try_recv(),
            Ok(ferryx_rd_proto::SecureAttentionResult::Accepted)
        );

        // Response arriving before bind_sas_request_id still resolves the pending waiter.
        let rx = shared.begin_sas().expect("waiter registers after resolve");
        shared.resolve_sas(ferryx_rd_proto::SecureAttentionResponse {
            request_id: 8,
            result: ferryx_rd_proto::SecureAttentionResult::PermissionDenied,
        });
        shared.bind_sas_request_id(8);
        assert_eq!(
            rx.try_recv(),
            Ok(ferryx_rd_proto::SecureAttentionResult::PermissionDenied)
        );

        // Late response for an earlier request arriving before bind must not hijack the new id.
        let rx = shared.begin_sas().expect("waiter registers for retry");
        shared.resolve_sas(ferryx_rd_proto::SecureAttentionResponse {
            request_id: 8,
            result: ferryx_rd_proto::SecureAttentionResult::Failed,
        });
        shared.bind_sas_request_id(9);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        shared.resolve_sas(ferryx_rd_proto::SecureAttentionResponse {
            request_id: 9,
            result: ferryx_rd_proto::SecureAttentionResult::Accepted,
        });
        assert_eq!(
            rx.try_recv(),
            Ok(ferryx_rd_proto::SecureAttentionResult::Accepted)
        );

        let rx = shared.begin_sas().expect("waiter registers before clear");
        shared.clear_sas();
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(shared.begin_sas().is_ok());
    }

    #[test]
    fn format_host_capture_error_classifies_known_macos_causes() {
        assert!(
            format_host_capture_error("capture failed: no display is available")
                .contains("No active display")
        );
        assert!(format_host_capture_error(
            "capture failed: Screen Recording access is not granted"
        )
        .contains("Screen Recording permission"));
        assert!(format_host_capture_error(
            "capture failed: macOS GUI display session is unavailable"
        )
        .contains("macOS GUI display session"));
        assert_eq!(
            format_host_capture_error("encoder timeout"),
            "Host screen capture failed: encoder timeout"
        );
    }

    #[test]
    fn viewer_canvas_jpeg_encoder_reuses_scratch_for_wire_messages() {
        let mut encoder = ferryx_rd_app::Nv12JpegEncoder::default();
        let make_frame = |luma: u8| ferryx_rd_decode::Nv12Frame {
            width: 32,
            height: 24,
            y_stride: 32,
            uv_stride: 32,
            y_plane: vec![luma; 32 * 24],
            uv_plane: vec![128; 32 * 12],
            timestamp_ms: 0,
        };
        let jpeg1 = encoder.encode(&make_frame(80), 75).unwrap();
        let msg1 = wire::encode_video_message(32, 24, 1, jpeg1);
        let cap = encoder.rgb_capacity();
        assert!(msg1.len() > 20);

        let jpeg2 = encoder.encode(&make_frame(160), 75).unwrap();
        let msg2 = wire::encode_video_message(32, 24, 2, jpeg2);
        assert_eq!(encoder.rgb_capacity(), cap);
        assert_ne!(msg1, msg2);
    }

    #[test]
    fn viewer_loopback_udp_buffer_and_nv12_pool_smoke() {
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind loopback udp");
        let (rcv, snd) = ferryx_rd_net::configure_std_udp_buffers(
            &udp,
            ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES,
        );
        assert!(rcv.is_some() && snd.is_some());

        let mut pool = ferryx_rd_decode::Nv12PlanePool::new();
        let (mut y, mut uv) = pool.take_planes(64 * 64, 64 * 32);
        y.resize(64 * 64, 16);
        uv.resize(64 * 32, 128);
        let y_ptr = y.as_ptr();
        let uv_ptr = uv.as_ptr();
        pool.recycle(ferryx_rd_decode::Nv12Frame {
            width: 64,
            height: 64,
            y_stride: 64,
            uv_stride: 64,
            y_plane: y,
            uv_plane: uv,
            timestamp_ms: 1,
        });
        let (y2, uv2) = pool.take_planes(64 * 64, 64 * 32);
        assert_eq!(y2.as_ptr(), y_ptr);
        assert_eq!(uv2.as_ptr(), uv_ptr);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_viewer_canvas_jpeg_encode_1080p_reuse() {
        use std::hint::black_box;

        let frame = ferryx_rd_decode::Nv12Frame {
            width: 1920,
            height: 1080,
            y_stride: 1920,
            uv_stride: 1920,
            y_plane: vec![128; 1920 * 1080],
            uv_plane: vec![128; 1920 * 540],
            timestamp_ms: 0,
        };
        let mut encoder = ferryx_rd_app::Nv12JpegEncoder::default();
        let _ = encoder.encode(&frame, 70).unwrap();
        let cap = encoder.rgb_capacity();

        let iters = 10u32;
        let t0 = Instant::now();
        for i in 0..iters {
            let jpeg = encoder.encode(black_box(&frame), 70).unwrap();
            let msg = wire::encode_video_message(frame.width, frame.height, u64::from(i), jpeg);
            black_box(msg);
        }
        assert_eq!(encoder.rgb_capacity(), cap);
        let avg_ms = t0.elapsed().as_secs_f64() * 1e3 / f64::from(iters);
        println!("10WH_BENCH viewer_canvas_jpeg_1080p_reuse_ms={avg_ms:.3} cap_bytes={cap}");
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_viewer_loopback_udp_burst_delivery() {
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let tx = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind tx");
        let (granted_rcv, _) =
            ferryx_rd_net::configure_std_udp_buffers(&rx, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
        let _ =
            ferryx_rd_net::configure_std_udp_buffers(&tx, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
        rx.set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let target = rx.local_addr().expect("rx addr");
        let payload = [0xAB_u8; 1200];
        let burst = 1000_usize;

        let t0 = Instant::now();
        let mut sent = 0_usize;
        for _ in 0..burst {
            if tx.send_to(&payload, target).is_ok() {
                sent += 1;
            }
        }
        let mut received = 0_usize;
        let mut scratch = [0_u8; 1500];
        while received < sent {
            match rx.recv_from(&mut scratch) {
                Ok((n, _)) if n == payload.len() => received += 1,
                _ => break,
            }
        }
        let elapsed_us = t0.elapsed().as_micros();
        let drop_pct = if sent == 0 {
            100.0
        } else {
            ((sent - received) as f64 / sent as f64) * 100.0
        };
        let granted_rcv_bytes = granted_rcv.unwrap_or(0);
        eprintln!(
            "10WH_BENCH viewer_loopback_udp_4m granted_rcv_bytes={granted_rcv_bytes} sent={sent} received={received} drop_pct={drop_pct:.2} elapsed_us={elapsed_us}"
        );
        assert!(
            received > 0,
            "loopback UDP socket must receive burst frames"
        );
        // Only assert zero drops when the OS actually granted >= 2 MiB (Linux containers
        // with default net.core.rmem_max=208 KiB silently clamp SO_RCVBUF below 4 MiB).
        if granted_rcv_bytes >= 2 * 1024 * 1024 {
            assert_eq!(
                received, sent,
                "4 MiB loopback UDP buffer must absorb burst"
            );
        }
    }

    #[test]
    fn jpeg_latest_slot_drops_stale_frames_and_keeps_newest() {
        let slot = LatestSlot::<u32>::new();
        assert!(!slot.push(1));
        assert!(slot.push(2));
        assert!(slot.push(3));
        assert!(slot.push(4));
        assert_eq!(slot.take(), Some(4));

        assert!(!slot.push(5));
        assert_eq!(slot.take(), Some(5));
    }

    #[test]
    fn jpeg_latest_slot_shuts_down_blocked_worker_on_close() {
        let slot = Arc::new(LatestSlot::<u32>::new());
        let worker_slot = Arc::clone(&slot);
        let worker = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(v) = worker_slot.take() {
                seen.push(v);
            }
            seen
        });
        slot.push(10);
        // Yield briefly so the worker consumes 10, then close while blocked on take().
        std::thread::sleep(Duration::from_millis(10));
        slot.close();
        let seen = worker.join().expect("worker joined cleanly");
        assert!(seen.is_empty() || seen == vec![10]);
        assert!(!slot.push(99));
        assert_eq!(slot.take(), None);
    }
}
