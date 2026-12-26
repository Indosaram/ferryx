//! Remote desktop viewer: connects the ferryx-rd `ClientSession` to a paired host through
//! the Ferryx secure transport and streams decoded frames to the WebView.
//!
//! Flow per session: `POST /api/v1/remote-desktop/pair` once (record cached in a file
//! store under the Ferryx data dir), open the `/api/v1/remote-desktop/stream` socket,
//! bridge it to a loopback TCP listener and UDP socket, and run `ClientSession` against
//! that loopback endpoint on a dedicated std thread. TLS-PSK and the UDP AEAD stay end to
//! end between the session and the host; the bridge only carries bytes.

/// Whether this build carries the remote desktop client.
#[tauri::command]
pub fn cmd_rd_supported() -> bool {
    cfg!(feature = "remote-desktop")
}

#[cfg(feature = "remote-desktop")]
pub use ferryx_rd_app::ipc_wire as wire;

#[cfg(feature = "remote-desktop")]
const _: () = assert!(
    wire::FRAME_KIND_CURSOR == crate::ipc::remote_desktop_media::FRAME_KIND_CURSOR
);

// ---- session runtime ----

#[cfg(feature = "remote-desktop")]
pub mod viewer {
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
        detect_codec, CodecKind, DecodedVideoFrame, HardwareAcceleration, HevcDecoder,
    };
    use ferryx_rd_proto::{
        ControlMessage, DisplayModeStatus, StreamCodecPreference, StreamOptionsActive,
        StreamOptionsRequest,
    };
    use parking_lot::Mutex;
    use serde::{Deserialize, Serialize};
    use tauri::ipc::{Channel, Response};

    use super::mic::{MicPane, MicReporter, MicSessionGuard, SWITCHBOARD};
    use super::wire::{self, RdDisplayInfo, RdDisplayModes, RdSessionMeta};
    use crate::ipc::remote_desktop_codec::{CodecAction, RdCodecPolicy};
    use crate::ipc::remote_desktop_media::{RdAudioPlayer, RdClipboardBridge, RdCursorEncoder};
    use crate::ipc::remote_desktop_mic::{CpalMicSource, MicTransport, RdMicState, RdMicUplink};
    use crate::ipc::remote_desktop_stats::RdTelemetry;
    use crate::ipc::remote_desktop_surface::RdNativeSurface;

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
            let (width, height, active_display, codec, target_fps) =
                match stream_state.active.as_ref() {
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
            RdSessionMeta {
                route: (*self.route.lock()).to_owned(),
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

        pub(super) fn frames_channel(&self) -> &Channel<Response> {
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
        pub fn begin_sas(
            &self,
        ) -> Result<mpsc::Receiver<ferryx_rd_proto::SecureAttentionResult>, ()> {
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
    pub fn send_stream_options(
        session: &ClientSession,
        shared: &ViewerShared,
        force: bool,
    ) -> bool {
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

    pub(super) fn emit_notice_on(frames: &Channel<Response>, level: &str, message: &str) {
        let _ = frames.send(Response::new(wire::encode_notice_message(level, message)));
    }

    pub(super) fn clipboard_oversized_notice_message(limit: usize) -> String {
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
    pub(super) fn poll_and_push_local_clipboard(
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
        shared.clear_sas();
        shared.session_handle.lock().take();
        let _ = session.disconnect();
        shared.audio.lock().stop();
        // The GUI's stderr goes to /dev/null, so the shared private log is the only durable
        // place a viewer-side end reason survives; without it an SSH reconnect loop leaves only
        // the host's "unexpected EOF" and no word on which side gave up or why.
        crate::daemon::logging::append_record(&viewer_event_record(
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
        let ready = match session.connect_with_pairing_via(
            pairing,
            "127.0.0.1",
            loopback_tcp,
            loopback_udp,
        ) {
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

        while !stop.load(Ordering::SeqCst) && ended.is_none() {
            if signals.viewer_closed.load(Ordering::SeqCst) {
                ended = Some("The viewer closed".to_owned());
                break;
            }
            let mut meta_dirty = false;
            while let Ok(event) = tcp_runtime.events().try_recv() {
                match event {
                    Ok(SessionEvent::StreamConfig(ControlMessage::SessionEnded(_))) => {
                        ended = Some("The host ended the session".to_owned());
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
                    shared.clear_sas();
                    // A recovered reconnect never reaches the end record, so a loop of them
                    // would otherwise leave no viewer-side trace at all.
                    crate::daemon::logging::append_record(&viewer_event_record(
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
                    let message = cursor_encoder
                        .encode(&cursor, |id| session.cursor_shape(id).ok().flatten());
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
        shared.clear_sas();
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
        /// Drawn natively or sent as JPEG.
        Yes,
        /// JPEG pacing skipped this picture.
        Skipped,
        ChannelClosed,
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

    fn present_native(shared: &ViewerShared, picture: &DecodedVideoFrame) -> NativeOutcome {
        let (outcome, failed) = {
            let mut guard = shared.surface_slot.lock();
            let slot = &mut *guard;
            let Some(surface) = slot.surface.as_mut() else {
                return NativeOutcome::NotAttached;
            };
            surface.set_stretch(shared.stretch_presentation.load(Ordering::Relaxed));
            match surface.present_frame(picture) {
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
        let mut last_jpeg: Option<Instant> = None;

        while let Some((queue, (frame, received))) = shared.frame_queue.next_frame() {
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
            let (decoded, accel) =
                match dec.decode_with_color(&frame.data, i64::from(frame.timestamp_ms)) {
                    Ok(decoded) => (decoded, dec.acceleration()),
                    Err(error) => {
                        tracing::debug!(%error, "remote desktop decode failed");
                        decoder = None;
                        recover(&session, &queue);
                        continue;
                    }
                };
            let decode_us = micros(decode_started.elapsed());
            let Some(picture) = decoded.into_iter().last() else {
                continue;
            };
            *shared.last_frame_size.lock() = (picture.frame.width, picture.frame.height);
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

            let present_started = Instant::now();
            let mut presented = None;
            match if shared.canvas_presentation.load(Ordering::SeqCst) {
                NativeOutcome::NotAttached
            } else {
                present_native(&shared, &picture)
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
            #[cfg(not(target_os = "macos"))]
            if presented.is_none() {
                // This frame goes to the canvas, so the older picture must not follow it.
                shared.last_picture.lock().take();
            }
            let presented = presented.unwrap_or_else(|| {
                // JPEG pacing follows the window's live refresh rate.
                let jpeg_interval = Duration::from_secs(1) / shared.present_fps();
                if last_jpeg.is_some_and(|at| at.elapsed() < jpeg_interval) {
                    return Presented::Skipped;
                }
                match ferryx_rd_app::nv12_frame_to_jpeg(
                    &picture.frame,
                    shared.jpeg_quality.load(Ordering::Relaxed).clamp(30, 95) as u8,
                ) {
                    Ok(jpeg) => {
                        let message = wire::encode_video_message(
                            picture.frame.width,
                            picture.frame.height,
                            u64::from(frame.header.frame_id),
                            &jpeg,
                        );
                        if frames.send(Response::new(message)).is_err() {
                            return Presented::ChannelClosed;
                        }
                        last_jpeg = Some(Instant::now());
                        Presented::Yes
                    }
                    Err(error) => {
                        tracing::debug!(%error, "remote desktop jpeg encode failed");
                        Presented::Skipped
                    }
                }
            });
            match presented {
                Presented::Yes => {
                    let now = Instant::now();
                    shared.telemetry.lock().record_frame_at(
                        decode_us,
                        micros(now.saturating_duration_since(present_started)),
                        micros(now.saturating_duration_since(received)),
                        picture.frame.width,
                        picture.frame.height,
                        now,
                    );
                    let _ = session.frame_presented(frame.header.frame_id);
                }
                Presented::Skipped => {}
                Presented::ChannelClosed => {
                    signals.viewer_closed.store(true, Ordering::SeqCst);
                    break;
                }
            }
            #[cfg(not(target_os = "macos"))]
            if native_backend {
                *shared.last_picture.lock() = Some((frame.header.frame_id, picture));
                // The canvas took over during this frame and found only the one before.
                if shared.canvas_presentation.load(Ordering::SeqCst) {
                    shared.send_last_picture(&frames);
                }
            }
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
                        total_chunks: 1,
                        total_size: 1,
                    },
                    data: vec![1],
                    timestamp_ms: id,
                },
                Instant::now(),
            )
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
    }
}

/// Active remote-desktop keyboard shortcut capture target for a desktop window.
#[cfg(feature = "remote-desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdCaptureTarget {
    pub window_label: String,
    pub session_id: String,
    pub capture_shortcuts: bool,
    pub remap_cmd_to_ctrl: bool,
}

/// One page of an app window. A reload or a crash replaces the page while the window and its label
/// stay, so a session belongs to the page that opened it, not to the label.
#[cfg(feature = "remote-desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdPage {
    pub window_label: String,
    pub generation: u64,
}

#[cfg(feature = "remote-desktop")]
impl RdPage {
    fn is_replaced_by(&self, page: &Self) -> bool {
        self.window_label == page.window_label && self.generation < page.generation
    }
}

/// Tauri-managed state coordinating native OS shortcut capture and clipboard flushing
/// with active remote desktop sessions.
#[cfg(feature = "remote-desktop")]
#[derive(Clone, Default)]
pub struct RemoteDesktopState {
    active_capture: std::sync::Arc<parking_lot::RwLock<Option<RdCaptureTarget>>>,
    /// The generation of each window's page. Labels stay after their window closes, so a window
    /// that reuses one never repeats a generation.
    pages: std::sync::Arc<parking_lot::Mutex<std::collections::HashMap<String, u64>>>,
}

/// Stops the microphones, then ends the sessions, of the pages that `page` replaced.
#[cfg(feature = "remote-desktop")]
fn end_pages_before(page: &RdPage) {
    mic::SWITCHBOARD.close_pages_before(page);
    commands::end_sessions_before(page);
}

#[cfg(feature = "remote-desktop")]
impl RemoteDesktopState {
    pub fn set_capture(
        &self,
        window_label: String,
        session_id: Option<String>,
        capture_shortcuts: bool,
        remap_cmd_to_ctrl: bool,
    ) {
        let mut guard = self.active_capture.write();
        match session_id {
            Some(session_id) => {
                *guard = Some(RdCaptureTarget {
                    window_label,
                    session_id,
                    capture_shortcuts,
                    remap_cmd_to_ctrl,
                });
            }
            None => {
                if guard
                    .as_ref()
                    .is_some_and(|target| target.window_label == window_label)
                {
                    *guard = None;
                }
            }
        }
    }

    pub fn clear_session(&self, session_id: &str) {
        let mut guard = self.active_capture.write();
        if guard
            .as_ref()
            .is_some_and(|target| target.session_id == session_id)
        {
            *guard = None;
        }
    }

    /// The page a window shows now.
    pub fn page(&self, window_label: &str) -> RdPage {
        RdPage {
            window_label: window_label.to_owned(),
            generation: self.pages.lock().get(window_label).copied().unwrap_or(0),
        }
    }

    /// The window's page is gone: it was replaced, its process died, or the window closed. Its
    /// microphones stop and its sessions end; those of the window's next page are never touched,
    /// however late that happens.
    pub fn end_page(&self, window_label: &str) {
        *self
            .pages
            .lock()
            .entry(window_label.to_owned())
            .or_default() += 1;
        let next = self.page(window_label);
        // Closing can wait for a capture frame in progress, so it leaves the window event thread.
        std::thread::spawn(move || end_pages_before(&next));
        let mut guard = self.active_capture.write();
        if guard
            .as_ref()
            .is_some_and(|target| target.window_label == window_label)
        {
            *guard = None;
        }
    }

    pub fn is_window_capturing(&self, window_label: &str) -> bool {
        let guard = self.active_capture.read();
        guard.as_ref().is_some_and(|target| {
            target.capture_shortcuts
                && target.window_label == window_label
                && commands::has_live_session(&target.session_id)
        })
    }

    /// Reads current local clipboard text/image via `RdClipboardBridge` and immediately
    /// pushes any new local selection onto the session TCP stream before a paste chord.
    pub fn flush_local_clipboard_before_paste(&self, session_id: &str) {
        commands::flush_local_clipboard_before_paste(session_id);
    }

    /// Forwards a captured native macOS key event directly to the active remote desktop
    /// session for `window_label`. Returns `true` when the key was handled and dispatched.
    pub fn handle_macos_captured_key(
        &self,
        window_label: &str,
        mac_key_code: u16,
        down: bool,
        modifiers_bits: u16,
    ) -> bool {
        let target = {
            let guard = self.active_capture.read();
            guard
                .as_ref()
                .filter(|target| target.capture_shortcuts && target.window_label == window_label)
                .map(|target| (target.session_id.clone(), target.remap_cmd_to_ctrl))
        };
        let Some((session_id, remap_cmd_to_ctrl)) = target else {
            return false;
        };
        commands::handle_macos_captured_key(
            &session_id,
            remap_cmd_to_ctrl,
            mac_key_code,
            down,
            modifiers_bits,
        )
    }
}

#[cfg(feature = "remote-desktop")]
pub mod mic;

/// Registered in `lib.rs` by full path so tauri's per-command macros resolve.
#[cfg(feature = "remote-desktop")]
pub mod commands {
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::Arc;

    use ferryx_rd_app::frame_queue::PlayoutMode;
    use ferryx_rd_app::{ClientSession, PairingStore, SessionConfig};
    use ferryx_rd_proto::{
        ControlMessage, DisplayMode, DisplayModeRequest, InputEvent, StreamCodecPreference,
    };
    use parking_lot::Mutex;
    use serde::{Deserialize, Serialize};
    use tauri::ipc::{Channel, Response};
    use tauri::Manager;

    use super::transport::{
        self, rd_error, RD_CONNECT_FAILED, RD_NOT_FOUND, RD_PERMISSION_REQUIRED, RD_UNSUPPORTED,
    };
    use super::viewer::{self, RdScaleMode, ViewerRuntime};
    use super::wire::{
        self, InputMapper, RdDisplayMode, RdInputEvent, RdSessionMeta, RdSpecialKeyAction,
        RdStreamOptions,
    };
    use crate::ipc::display_refresh::{self, DisplayRefreshInfo};
    use crate::ipc::error::IpcError;
    use crate::ipc::remote_desktop_stats::RdSessionStats;
    use crate::ipc::remote_desktop_surface::RdNativeSurface;
    use crate::paired_host::client::MachineClient;
    use crate::paired_host::inventory::{AuthStatus, GrantScope};
    use crate::paired_host::service::PairedHostService;
    use crate::scoped_contracts::Epoch;

    const PAIRING_FILE: &str = "remote-desktop-pairings.json";
    const MAX_EVENTS_PER_CALL: usize = 512;
    const RD_INVALID_OPTIONS: &str = "RD_INVALID_OPTIONS";

    /// Optional `cmd_rd_connect` settings; every field may be omitted.
    #[derive(Debug, Clone, Default, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdConnectOptions {
        pub playout_mode: Option<PlayoutMode>,
        pub scale_mode: Option<RdScaleMode>,
        pub viewport_width: Option<u32>,
        pub viewport_height: Option<u32>,
        pub audio_muted: Option<bool>,
        pub audio_volume: Option<f32>,
    }

    /// `cmd_rd_set_options` changes; omitted fields keep their current value.
    #[derive(Debug, Clone, Default, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdStreamOptionsUpdate {
        pub playout_mode: Option<PlayoutMode>,
        pub scale_mode: Option<RdScaleMode>,
        pub viewport_width: Option<u32>,
        pub viewport_height: Option<u32>,
        /// `"auto" | "hevc" | "h264"`.
        pub codec: Option<String>,
        pub clipboard_enabled: Option<bool>,
        pub canvas_presentation: Option<bool>,
        /// Optional so an older renderer that never sends it keeps aspect-fit.
        pub stretch_presentation: Option<bool>,
        pub retry_renderer: Option<bool>,
    }

    /// The renderer's `RdLogicalBounds` (`LogicalBounds` itself has no serde shape).
    #[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdLogicalBounds {
        pub x: f64,
        pub y: f64,
        pub width: f64,
        pub height: f64,
        pub scale_factor: f64,
    }

    impl From<RdLogicalBounds> for crate::native_terminal::LogicalBounds {
        fn from(bounds: RdLogicalBounds) -> Self {
            Self {
                x: bounds.x,
                y: bounds.y,
                width: bounds.width,
                height: bounds.height,
                scale_factor: bounds.scale_factor,
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdSurfaceAttachResponse {
        /// `"wgpu" | "canvas2d"`.
        pub backend: String,
        pub reason: Option<String>,
    }

    fn parse_codec(codec: &str) -> Result<StreamCodecPreference, IpcError> {
        match codec {
            "auto" => Ok(StreamCodecPreference::Auto),
            "hevc" => Ok(StreamCodecPreference::Hevc),
            "h264" => Ok(StreamCodecPreference::H264),
            other => Err(rd_error(
                RD_INVALID_OPTIONS,
                format!("Unknown remote desktop codec: {other}"),
            )),
        }
    }

    fn session_or_not_found(id: &str) -> Result<Arc<RdSession>, IpcError> {
        find_session(id)
            .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))
    }

    #[derive(Debug, Clone)]
    enum RdTransferTarget {
        Paired { host_id: String, generation: Epoch },
        Ssh(crate::ssh::SshHost),
    }

    #[derive(Debug, Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdUploadedFile {
        pub remote_path: String,
        pub byte_length: usize,
    }

    #[derive(Debug, Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdDownloadedFile {
        pub local_path: String,
        pub remote_path: String,
        pub byte_length: usize,
    }

    enum RdInputOp {
        FlushClipboard,
        Events(Vec<InputEvent>),
        UnicodeText { text: String, x: f32, y: f32 },
        TriggerFastClipboardPoll,
    }

    struct RdInputJob {
        ops: Vec<RdInputOp>,
        reply: Option<tokio::sync::oneshot::Sender<Result<(), IpcError>>>,
    }

    struct RdSession {
        session_id: String,
        /// The page that opened this session and the only one that can show it.
        page: super::RdPage,
        session: ClientSession,
        target: RdTransferTarget,
        mapper: Mutex<InputMapper>,
        runtime: Arc<ViewerRuntime>,
        stop: Arc<AtomicBool>,
        bridge_stop: tokio::sync::watch::Sender<bool>,
        /// Telemetry, audio, native surface, frame queue, session handle and clipboard,
        /// shared with the `ferryx-rd-recv` / `ferryx-rd-decode` threads.
        shared: viewer::ViewerShared,
        /// `ferryx-rd-recv`; it joins `ferryx-rd-decode` itself before exiting.
        recv_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        /// Ordered FIFO input/clipboard-flush channel shared by `cmd_rd_input` and native
        /// macOS shortcut capture so key events and pre-paste flushes never reorder.
        input_tx: Mutex<Option<std::sync::mpsc::Sender<RdInputJob>>>,
        input_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
        /// Attached Tauri-managed capture state, cleared automatically when the session ends.
        capture_state: Mutex<Option<super::RemoteDesktopState>>,
    }

    fn map_input_session_error(error: ferryx_rd_app::SessionError) -> IpcError {
        match error {
            ferryx_rd_app::SessionError::PermissionDenied => rd_error(
                RD_PERMISSION_REQUIRED,
                "The host does not allow input from this session",
            ),
            other => rd_error(RD_CONNECT_FAILED, other.to_string()),
        }
    }

    fn execute_input_ops(
        session: &ClientSession,
        shared: &viewer::ViewerShared,
        runtime: &ViewerRuntime,
        ops: Vec<RdInputOp>,
    ) -> Result<(), IpcError> {
        for op in ops {
            match op {
                RdInputOp::FlushClipboard => {
                    viewer::poll_and_push_local_clipboard(
                        session,
                        shared,
                        runtime.frames_channel(),
                        true,
                    );
                }
                RdInputOp::Events(batch) => {
                    if !batch.is_empty() {
                        session
                            .send_inputs(&batch)
                            .map_err(map_input_session_error)?;
                    }
                }
                RdInputOp::UnicodeText { text, x, y } => {
                    session
                        .send_unicode_text_at(&text, x, y)
                        .map_err(map_input_session_error)?;
                }
                RdInputOp::TriggerFastClipboardPoll => {
                    shared.clipboard_poller.trigger_fast_poll();
                }
            }
        }
        Ok(())
    }

    impl RdSession {
        /// Stops pipeline threads and releases capture state, presenter and audio. Blocks while
        /// the receive thread winds down, so async callers run it on a blocking thread.
        fn shutdown(&self) {
            if let Some(state) = self.capture_state.lock().take() {
                state.clear_session(&self.session_id);
            }
            self.stop.store(true, Ordering::SeqCst);
            // Wakes a decoder parked on an empty queue and closes the FIFO input worker.
            self.shared.frame_queue.close();
            self.shared.clipboard_poller.stop();
            self.input_tx.lock().take();
            if let Some(input_thread) = self.input_thread.lock().take() {
                if input_thread.thread().id() != std::thread::current().id()
                    && input_thread.join().is_err()
                {
                    tracing::warn!("remote desktop input worker thread panicked");
                }
            }
            self.session.interrupt();
            self.bridge_stop.send_replace(true);
            let recv = self.recv_thread.lock().take();
            if let Some(recv) = recv {
                // on_exit runs on the receive thread itself; it must not join itself.
                if recv.thread().id() != std::thread::current().id() && recv.join().is_err() {
                    tracing::warn!("remote desktop receive thread panicked");
                }
            }
            self.shared.detach_surface();
            self.shared.audio.lock().stop();
        }
    }

    static SESSIONS: Mutex<Option<HashMap<String, Arc<RdSession>>>> = Mutex::new(None);

    fn remove_session(id: &str) -> Option<Arc<RdSession>> {
        SESSIONS
            .lock()
            .as_mut()
            .and_then(|sessions| sessions.remove(id))
    }

    /// Makes a new session reachable. Refused when its page went away while it was connecting:
    /// that page's cleanup may have run already.
    fn register_session(
        state: &super::RemoteDesktopState,
        entry: &Arc<RdSession>,
    ) -> Result<(), IpcError> {
        SESSIONS
            .lock()
            .get_or_insert_with(HashMap::new)
            .insert(entry.session_id.clone(), Arc::clone(entry));
        let page = state.page(&entry.page.window_label);
        if entry.page.is_replaced_by(&page) {
            super::end_pages_before(&page);
            return Err(rd_error(
                RD_CONNECT_FAILED,
                "The page that opened this remote desktop session is gone",
            ));
        }
        Ok(())
    }

    /// Ends the sessions of the pages that `page` replaced, each on a thread of its own because
    /// winding one down can wait for its link.
    pub(super) fn end_sessions_before(page: &super::RdPage) {
        let mut ended = Vec::new();
        if let Some(sessions) = SESSIONS.lock().as_mut() {
            sessions.retain(|_, entry| {
                let replaced = entry.page.is_replaced_by(page);
                if replaced {
                    ended.push(Arc::clone(entry));
                }
                !replaced
            });
        }
        for entry in ended {
            std::thread::spawn(move || entry.shutdown());
        }
    }

    fn find_session(id: &str) -> Option<Arc<RdSession>> {
        SESSIONS
            .lock()
            .as_ref()
            .and_then(|sessions| sessions.get(id).cloned())
    }

    pub(super) fn has_live_session(id: &str) -> bool {
        SESSIONS
            .lock()
            .as_ref()
            .is_some_and(|sessions| sessions.contains_key(id))
    }

    pub(super) fn flush_local_clipboard_before_paste(session_id: &str) {
        let Some(entry) = find_session(session_id) else {
            return;
        };
        viewer::poll_and_push_local_clipboard(
            &entry.session,
            &entry.shared,
            entry.runtime.frames_channel(),
            true,
        );
    }

    pub(super) fn handle_macos_captured_key(
        session_id: &str,
        remap_cmd_to_ctrl: bool,
        mac_key_code: u16,
        down: bool,
        modifiers_bits: u16,
    ) -> bool {
        let Some(entry) = find_session(session_id) else {
            return false;
        };
        let host_os = entry.session.host_os();
        let mapped = {
            let mut mapper = entry.mapper.lock();
            mapper.set_host_os(host_os);
            mapper.set_remap_cmd_to_ctrl(remap_cmd_to_ctrl);
            mapper.map_mac_key(mac_key_code, down, modifiers_bits)
        };
        if mapped.is_empty() {
            return true;
        }
        let mut ops = Vec::new();
        let mut pending = Vec::new();
        for ev in mapped {
            if wire::is_paste_chord(&ev, host_os) {
                if !pending.is_empty() {
                    ops.push(RdInputOp::Events(std::mem::take(&mut pending)));
                }
                ops.push(RdInputOp::FlushClipboard);
                pending.push(ev);
            } else {
                let copy_or_cut = wire::is_copy_or_cut_chord(&ev, host_os);
                pending.push(ev);
                if copy_or_cut {
                    ops.push(RdInputOp::Events(std::mem::take(&mut pending)));
                    ops.push(RdInputOp::TriggerFastClipboardPoll);
                }
            }
        }
        if !pending.is_empty() {
            ops.push(RdInputOp::Events(pending));
        }
        let tx = entry.input_tx.lock().clone();
        match tx {
            Some(tx) => tx.send(RdInputJob { ops, reply: None }).is_ok(),
            None => false,
        }
    }

    /// The GUI reads the same paired-host inventory the daemon owns, under the same data dir.
    fn data_dir() -> Result<PathBuf, IpcError> {
        crate::remote::auth::canonical_identity_dir()
            .map_err(|message| rd_error(RD_CONNECT_FAILED, message))
    }

    fn now_unix_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }

    #[derive(Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RdConnectResponse {
        pub rd_session_id: String,
    }

    /// Re-sends the stream options of a connected session on a blocking thread (the
    /// control socket write may wait). No-op before the session is connected.
    async fn renegotiate(shared: &viewer::ViewerShared, force: bool) -> Result<(), IpcError> {
        let session = shared.session_handle.lock().clone();
        let Some(session) = session else {
            return Ok(());
        };
        let shared = shared.clone();
        crate::ipc::run_blocking(move || {
            viewer::send_stream_options(&session, &shared, force);
            Ok(())
        })
        .await
    }

    /// Follows the viewing window's monitor: a refresh transition retargets presentation
    /// and asks the host for the new rate. Ends with the session's bridge stop signal.
    fn spawn_refresh_watcher(
        window_label: String,
        shared: viewer::ViewerShared,
        mut stopped: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut changes = display_refresh::global_refresh_hub().subscribe();
        ferryx_foundation::task::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                if *stopped.borrow_and_update() {
                    return;
                }
                let change = tokio::select! {
                    biased;
                    changed = stopped.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        continue;
                    }
                    change = changes.recv() => change,
                };
                let change = match change {
                    Ok(change) => change,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => return,
                };
                if change.window_label != window_label || !shared.apply_refresh(change.refresh_hz) {
                    continue;
                }
                tracing::info!(
                    refresh_hz = change.refresh_hz,
                    "remote desktop follows refresh change"
                );
                if let Err(error) = renegotiate(&shared, false).await {
                    tracing::debug!(%error, "remote desktop refresh renegotiation failed");
                }
            }
        });
    }

    // These commands take the calling native Window, never WebviewWindow: Tauri refuses to
    // extract a WebviewWindow once the window hosts a child webview (an embedded browser
    // tab), and that refusal reached the UI as an unstructured IPC error.
    #[tauri::command]
    pub async fn cmd_rd_connect<R: tauri::Runtime>(
        window: tauri::Window<R>,
        host_id: String,
        options: Option<RdConnectOptions>,
        frames: Channel<Response>,
    ) -> Result<RdConnectResponse, IpcError> {
        let options = options.unwrap_or_default();
        let rd_state = window.state::<super::RemoteDesktopState>().inner().clone();
        let page = rd_state.page(window.label());
        let own_page = page.clone();
        // The AppKit/GTK query may wait on the main thread; keep it off the reactor.
        let refresh_window = window.clone();
        let refresh = crate::ipc::run_blocking(move || {
            // The page before this one may still be winding down; its microphone must be off
            // before this one opens a session.
            super::mic::SWITCHBOARD.close_pages_before(&own_page);
            Ok(display_refresh::query_window_refresh_rate(&refresh_window))
        })
        .await?;
        // Seeds the hub so the next monitor switch is a transition the watcher sees.
        if let Some(change) =
            display_refresh::global_refresh_hub().observe(window.label(), refresh.clone())
        {
            use tauri::Emitter as _;
            let _ = window.emit("rd-display-refresh-changed", change);
        }
        let dir = data_dir()?;
        let service = PairedHostService::open(dir.clone());
        let paired_hosts = service
            .list()
            .await
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.message))?;

        let (pairing, bridge_kind, initial_route): (
            ferryx_rd_app::PairingRecord,
            transport::BridgeKind,
            &'static str,
        ) = if let Some(ssh_host_id) = host_id.strip_prefix(transport::SSH_HOST_PREFIX) {
            if let Some(paired) = paired_hosts.into_iter().find(|candidate| {
                candidate.ssh_host_id.as_deref() == Some(ssh_host_id)
                    && candidate.grant_scope == GrantScope::Machine
                    && candidate.auth_status == AuthStatus::Paired
            }) {
                let client = Arc::new(MachineClient::new());
                let body = client
                    .remote_desktop_pair(&service, paired.host_id.clone(), paired.generation)
                    .await
                    .map_err(|error| transport::map_client_error(&error))?;
                let pairing = transport::pairing_record(&body, now_unix_ms())?;
                let first = client
                    .remote_desktop_stream_with_transport(
                        &service,
                        paired.host_id.clone(),
                        paired.generation,
                    )
                    .await
                    .map_err(|error| transport::map_client_error(&error))?;
                let initial_route = first.transport.route().as_str();
                (
                    pairing,
                    transport::BridgeKind::Paired {
                        first,
                        client,
                        service,
                        host_id: paired.host_id,
                        generation: paired.generation,
                    },
                    initial_route,
                )
            } else {
                let store_path = crate::ipc::ssh::get_ssh_store_path(window.app_handle())?;
                let ssh_id = ssh_host_id.to_owned();
                let ssh_host = crate::ipc::run_blocking(move || {
                    crate::ssh::projects::enabled_host(&store_path, &ssh_id)
                })
                .await?;
                let opened = transport::open_ssh_rd_bridge(&ssh_host, now_unix_ms()).await?;
                (
                    opened.pairing,
                    transport::BridgeKind::Ssh {
                        first: opened.stream,
                        host: ssh_host,
                    },
                    "direct",
                )
            }
        } else {
            let host = paired_hosts
                .into_iter()
                .find(|host| host.host_id == host_id)
                .ok_or_else(|| rd_error(RD_NOT_FOUND, "That paired host is not known"))?;
            if host.grant_scope != GrantScope::Machine || host.auth_status != AuthStatus::Paired {
                return Err(rd_error(
                    RD_PERMISSION_REQUIRED,
                    "Remote desktop needs a current Machine pairing with control access",
                ));
            }
            let client = Arc::new(MachineClient::new());
            let body = client
                .remote_desktop_pair(&service, host_id.clone(), host.generation)
                .await
                .map_err(|error| transport::map_client_error(&error))?;
            let pairing = transport::pairing_record(&body, now_unix_ms())?;
            let first = client
                .remote_desktop_stream_with_transport(&service, host_id.clone(), host.generation)
                .await
                .map_err(|error| transport::map_client_error(&error))?;
            let initial_route = first.transport.route().as_str();
            (
                pairing,
                transport::BridgeKind::Paired {
                    first,
                    client,
                    service,
                    host_id,
                    generation: host.generation,
                },
                initial_route,
            )
        };
        let store_path = dir.join(PAIRING_FILE);
        let record = pairing.clone();
        let path = store_path.clone();
        crate::ipc::run_blocking(move || {
            PairingStore::new(path).save(record).map_err(|error| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Could not store the remote desktop pairing: {error}"),
                )
            })
        })
        .await?;
        let local = |error: std::io::Error| {
            rd_error(
                RD_CONNECT_FAILED,
                format!("Remote desktop loopback failed: {error}"),
            )
        };
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(local)?;
        let udp = tokio::net::UdpSocket::bind(("127.0.0.1", 0))
            .await
            .map_err(local)?;
        let loopback_tcp = listener.local_addr().map_err(local)?.port();
        let loopback_udp = udp.local_addr().map_err(local)?.port();

        let mut config = SessionConfig::direct("127.0.0.1", "Ferryx");
        config.tcp_port = loopback_tcp;
        config.udp_port = loopback_udp;
        config.pairing_store_path = Some(store_path);
        let session = ClientSession::new(config)
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))?;
        let _ = session.set_abr_profile(viewer::abr_profile_for_route(initial_route));

        let rd_session_id = uuid::Uuid::new_v4().to_string();
        let (bridge_stop, bridge_stopped) = tokio::sync::watch::channel(false);
        let stop = Arc::new(AtomicBool::new(false));
        let shared = viewer::ViewerShared::new(
            &rd_session_id,
            refresh.refresh_hz,
            options.playout_mode.unwrap_or(PlayoutMode::Immediate),
        );
        {
            let mut stream = shared.stream.lock();
            if let Some(mode) = options.scale_mode {
                stream.set_scale_mode(mode);
            }
            if let (Some(width), Some(height)) = (options.viewport_width, options.viewport_height) {
                stream.set_viewport(width, height);
            }
        }
        if options.audio_muted.is_some() || options.audio_volume.is_some() {
            shared.audio.lock().set_audio(
                options.audio_muted.unwrap_or(false),
                options.audio_volume.unwrap_or(1.0),
            );
        }
        spawn_refresh_watcher(
            window.label().to_owned(),
            shared.clone(),
            bridge_stop.subscribe(),
        );
        let runtime = Arc::new(ViewerRuntime::new(initial_route, frames, shared.clone()));
        shared.mic.set_owner(page.clone());
        let mic_window = window.clone();
        let mic_session_id = rd_session_id.clone();
        runtime.on_mic_state(move |state| {
            use tauri::Emitter as _;
            let event = super::mic::RdMicStateEvent {
                rd_session_id: mic_session_id.clone(),
                state,
            };
            if let Err(error) = mic_window.emit(super::mic::MIC_STATE_EVENT, event) {
                tracing::debug!(%error, "microphone state not delivered");
            }
        });
        let transfer_target = match &bridge_kind {
            transport::BridgeKind::Paired {
                host_id,
                generation,
                ..
            } => RdTransferTarget::Paired {
                host_id: host_id.clone(),
                generation: *generation,
            },
            transport::BridgeKind::Ssh { host, .. } => RdTransferTarget::Ssh(host.clone()),
        };
        let (input_tx, input_rx) = std::sync::mpsc::channel::<RdInputJob>();
        let input_session = session.clone();
        let input_shared = shared.clone();
        let input_runtime = Arc::clone(&runtime);
        let input_thread = std::thread::Builder::new()
            .name("ferryx-rd-input".to_owned())
            .spawn(move || {
                while let Ok(job) = input_rx.recv() {
                    let result =
                        execute_input_ops(&input_session, &input_shared, &input_runtime, job.ops);
                    if let Some(reply) = job.reply {
                        let _ = reply.send(result);
                    }
                }
            })
            .map_err(|error| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Could not start the remote desktop input worker: {error}"),
                )
            })?;
        let entry = Arc::new(RdSession {
            session_id: rd_session_id.clone(),
            page,
            session: session.clone(),
            target: transfer_target,
            mapper: Mutex::new(InputMapper::default()),
            runtime: Arc::clone(&runtime),
            stop: Arc::clone(&stop),
            bridge_stop,
            shared: shared.clone(),
            recv_thread: Mutex::new(None),
            input_tx: Mutex::new(Some(input_tx)),
            input_thread: Mutex::new(Some(input_thread)),
            capture_state: Mutex::new(None),
        });
        register_session(&rd_state, &entry)?;

        let route_runtime = Arc::clone(&runtime);
        let route_session = session.clone();
        match bridge_kind {
            transport::BridgeKind::Paired {
                first,
                client,
                service,
                host_id,
                generation,
            } => {
                ferryx_foundation::task::spawn(transport::start_bridge(
                    listener,
                    udp,
                    first,
                    transport::StreamSource {
                        client,
                        service,
                        host_id,
                        generation,
                        on_route: Some(Arc::new(move |route| {
                            let _ = route_session
                                .set_abr_profile(viewer::abr_profile_for_route(route.as_str()));
                            route_runtime.set_route(route.as_str());
                            route_runtime.emit_meta(&route_session);
                        })),
                    },
                    bridge_stopped,
                    Some(Arc::clone(&shared.telemetry)),
                ));
            }
            transport::BridgeKind::Ssh { first, host } => {
                ferryx_foundation::task::spawn(transport::start_ssh_stdio_bridge(
                    listener,
                    udp,
                    first,
                    host,
                    bridge_stopped,
                    Some(Arc::clone(&shared.telemetry)),
                ));
            }
        }
        let exit_id = rd_session_id.clone();
        let spawned = std::thread::Builder::new()
            .name("ferryx-rd-recv".to_owned())
            .spawn(move || {
                viewer::run_with(
                    viewer::ViewerConfig {
                        session,
                        pairing,
                        loopback_tcp,
                        loopback_udp,
                        runtime,
                        stop,
                        on_exit: Box::new(move || {
                            if let Some(entry) = remove_session(&exit_id) {
                                entry.shutdown();
                            }
                        }),
                    },
                    shared,
                    viewer::ViewerOptions::default(),
                )
            });
        match spawned {
            Ok(recv) => *entry.recv_thread.lock() = Some(recv),
            Err(error) => {
                if let Some(entry) = remove_session(&rd_session_id) {
                    entry.shutdown();
                }
                return Err(rd_error(
                    RD_CONNECT_FAILED,
                    format!("Could not start the remote desktop session: {error}"),
                ));
            }
        }
        Ok(RdConnectResponse { rd_session_id })
    }

    #[tauri::command]
    pub async fn cmd_rd_input(
        rd_session_id: String,
        events: Vec<RdInputEvent>,
    ) -> Result<(), IpcError> {
        let entry = find_session(&rd_session_id)
            .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
        let slice = &events[..events.len().min(MAX_EVENTS_PER_CALL)];
        let mut total_unicode_units: usize = 0;
        for event in slice {
            if let RdInputEvent::UnicodeText { text } = event {
                total_unicode_units =
                    total_unicode_units.saturating_add(text.encode_utf16().count());
                if total_unicode_units > wire::MAX_UNICODE_TEXT_TOTAL_UNITS {
                    return Err(rd_error(
                        RD_INVALID_OPTIONS,
                        "Text input exceeds the 4096 UTF-16 code unit limit",
                    ));
                }
            }
        }
        let host_os = entry.session.host_os();
        let supports_wheel_unit = entry.session.supports_wheel_unit();
        let ops: Vec<RdInputOp> = {
            let mut mapper = entry.mapper.lock();
            mapper.set_host_os(host_os);
            mapper.set_supports_wheel_unit(supports_wheel_unit);
            let mut ops = Vec::new();
            let mut pending = Vec::new();
            for event in slice {
                match event {
                    RdInputEvent::UnicodeText { text } => {
                        if text.is_empty() {
                            continue;
                        }
                        if !pending.is_empty() {
                            ops.push(RdInputOp::Events(std::mem::take(&mut pending)));
                        }
                        let (x, y) = mapper.pointer_pos();
                        ops.push(RdInputOp::UnicodeText {
                            text: text.clone(),
                            x,
                            y,
                        });
                    }
                    other => {
                        for mapped in mapper.map_events(other) {
                            if wire::is_paste_chord(&mapped, host_os) {
                                if !pending.is_empty() {
                                    ops.push(RdInputOp::Events(std::mem::take(&mut pending)));
                                }
                                ops.push(RdInputOp::FlushClipboard);
                                pending.push(mapped);
                            } else {
                                let copy_or_cut = wire::is_copy_or_cut_chord(&mapped, host_os);
                                pending.push(mapped);
                                if copy_or_cut {
                                    ops.push(RdInputOp::Events(std::mem::take(&mut pending)));
                                    ops.push(RdInputOp::TriggerFastClipboardPoll);
                                }
                            }
                        }
                    }
                }
            }
            if !pending.is_empty() {
                ops.push(RdInputOp::Events(pending));
            }
            ops
        };
        if ops.is_empty() {
            return Ok(());
        }
        let tx = entry.input_tx.lock().clone();
        if let Some(tx) = tx {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            if tx
                .send(RdInputJob {
                    ops,
                    reply: Some(reply_tx),
                })
                .is_err()
            {
                return Err(rd_error(
                    RD_NOT_FOUND,
                    "That remote desktop session has ended",
                ));
            }
            return reply_rx
                .await
                .map_err(|_| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
        }
        crate::ipc::run_blocking(move || {
            execute_input_ops(&entry.session, &entry.shared, &entry.runtime, ops)
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_input_capture<R: tauri::Runtime>(
        window: tauri::Window<R>,
        state: tauri::State<'_, super::RemoteDesktopState>,
        session_id: Option<String>,
        capture_shortcuts: bool,
        remap_cmd_to_ctrl: bool,
    ) -> Result<(), IpcError> {
        let label = window.label().to_owned();
        if let Some(ref sid) = session_id {
            if let Some(entry) = find_session(sid) {
                entry.mapper.lock().set_remap_cmd_to_ctrl(remap_cmd_to_ctrl);
                *entry.capture_state.lock() = Some(state.inner().clone());
                state.set_capture(
                    label,
                    Some(sid.clone()),
                    capture_shortcuts,
                    remap_cmd_to_ctrl,
                );
            } else {
                state.clear_session(sid);
            }
        } else {
            state.set_capture(label, None, false, remap_cmd_to_ctrl);
        }
        Ok(())
    }

    #[tauri::command]
    pub async fn cmd_rd_read_local_clipboard() -> Result<String, IpcError> {
        crate::ipc::run_blocking(|| {
            crate::ipc::remote_desktop_media::read_local_clipboard_text()
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_write_local_clipboard(text: String) -> Result<(), IpcError> {
        if text.len() > ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize {
            return Err(rd_error(
                RD_INVALID_OPTIONS,
                "Clipboard text exceeds the 2 MiB remote desktop limit",
            ));
        }
        crate::ipc::run_blocking(move || {
            crate::ipc::remote_desktop_media::write_local_clipboard_text(&text)
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_stats(rd_session_id: String) -> Result<RdSessionStats, IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        let receiver = entry.session.receiver_snapshot().ok();
        let stats = entry
            .shared
            .telemetry
            .lock()
            .snapshot(receiver, std::time::Instant::now());
        Ok(stats)
    }

    #[tauri::command]
    pub async fn cmd_rd_display_refresh<R: tauri::Runtime>(
        window: tauri::Window<R>,
    ) -> Result<DisplayRefreshInfo, IpcError> {
        crate::ipc::run_blocking(move || Ok(display_refresh::query_window_refresh_rate(&window)))
            .await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_options(
        rd_session_id: String,
        options: RdStreamOptionsUpdate,
    ) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        let codec = options.codec.as_deref().map(parse_codec).transpose()?;
        let shared = &entry.shared;
        if options.retry_renderer == Some(true) {
            shared.retry_renderer.store(true, Ordering::SeqCst);
        }
        if let Some(canvas) = options.canvas_presentation {
            shared.canvas_presentation.store(canvas, Ordering::SeqCst);
            #[cfg(not(target_os = "macos"))]
            if canvas {
                let entry = Arc::clone(&entry);
                crate::ipc::run_blocking(move || {
                    entry
                        .shared
                        .send_last_picture(entry.runtime.frames_channel());
                    Ok(())
                })
                .await?;
            }
        }
        if let Some(stretch) = options.stretch_presentation {
            shared
                .stretch_presentation
                .store(stretch, Ordering::Relaxed);
        }
        if let Some(mode) = options.playout_mode {
            shared.set_playout_mode(mode);
        }
        {
            let mut stream = shared.stream.lock();
            if let Some(mode) = options.scale_mode {
                stream.set_scale_mode(mode);
            }
            if options.viewport_width.is_some() || options.viewport_height.is_some() {
                let (width, height) = stream.viewport();
                stream.set_viewport(
                    options.viewport_width.unwrap_or(width),
                    options.viewport_height.unwrap_or(height),
                );
            }
            if let Some(codec) = codec {
                stream.set_codec(codec);
            }
        }
        if let Some(enabled) = options.clipboard_enabled {
            let session = entry.session.clone();
            crate::ipc::run_blocking(move || {
                session
                    .set_clipboard_enabled(enabled)
                    .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
            })
            .await?;
        }
        // Unchanged settings produce no request; changed ones get the next request id.
        renegotiate(shared, false).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_audio(
        rd_session_id: String,
        muted: bool,
        volume: f32,
    ) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        let (active, underruns, drops) = {
            let mut audio = entry.shared.audio.lock();
            audio.set_audio(muted, volume);
            audio.stats()
        };
        entry
            .shared
            .telemetry
            .lock()
            .set_audio_stats(active, underruns, drops);
        entry.runtime.emit_meta(&entry.session);
        Ok(())
    }

    #[tauri::command]
    pub async fn cmd_rd_list_audio_devices(
    ) -> Result<Vec<crate::ipc::remote_desktop_media::RdAudioDeviceInfo>, IpcError> {
        crate::ipc::run_blocking(|| {
            crate::ipc::remote_desktop_media::list_audio_output_devices()
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_audio_device(
        rd_session_id: String,
        device_name: Option<String>,
    ) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        crate::ipc::run_blocking(move || {
            crate::ipc::remote_desktop_media::RdAudioPlayer::set_output_device(
                &entry.shared.audio,
                device_name,
            )
            .map_err(|error| rd_error(RD_INVALID_OPTIONS, error.to_string()))
        })
        .await
    }

    fn mic_not_ready() -> IpcError {
        rd_error(
            RD_CONNECT_FAILED,
            "The microphone is not ready for this session yet",
        )
    }

    /// The viewer's microphone switch; `rd-mic-state` carries the result.
    #[tauri::command]
    pub async fn cmd_rd_set_mic(rd_session_id: String, enabled: bool) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        // Waits for a capture frame in progress, so it stays off the reactor.
        crate::ipc::run_blocking(move || {
            super::mic::SWITCHBOARD
                .set_enabled(&entry.shared.mic, enabled)
                .ok_or_else(mic_not_ready)
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_list_mic_devices(
    ) -> Result<Vec<crate::ipc::remote_desktop_media::RdAudioDeviceInfo>, IpcError> {
        crate::ipc::run_blocking(|| {
            crate::ipc::remote_desktop_media::list_audio_input_devices()
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await
    }

    /// Selects the input device by name; `None` follows the system default. Never turns it on.
    #[tauri::command]
    pub async fn cmd_rd_set_mic_device(
        rd_session_id: String,
        device_name: Option<String>,
    ) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        crate::ipc::run_blocking(move || {
            entry
                .shared
                .mic
                .with(|mic| mic.set_device(device_name))
                .ok_or_else(mic_not_ready)
        })
        .await
    }

    pub(crate) fn parse_mac_address(mac: &str) -> Result<[u8; 6], IpcError> {
        let hex: String = mac
            .trim()
            .chars()
            .filter(|ch| *ch != ':' && *ch != '-' && *ch != '.')
            .collect();
        if hex.len() != 12 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return Err(rd_error(
                RD_INVALID_OPTIONS,
                "Enter a valid 6-byte MAC address (for example AA:BB:CC:DD:EE:FF)",
            ));
        }
        let mut out = [0u8; 6];
        for i in 0..6 {
            out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|_| rd_error(RD_INVALID_OPTIONS, "Invalid MAC address"))?;
        }
        Ok(out)
    }

    pub(crate) fn build_wol_magic_packet(mac: [u8; 6]) -> [u8; 102] {
        let mut packet = [0u8; 102];
        packet[..6].fill(0xFF);
        for i in 0..16 {
            packet[6 + i * 6..6 + (i + 1) * 6].copy_from_slice(&mac);
        }
        packet
    }

    #[tauri::command]
    pub async fn cmd_rd_wake_on_lan(
        mac_address: String,
        broadcast_addr: Option<String>,
    ) -> Result<(), IpcError> {
        let mac = parse_mac_address(&mac_address)?;
        let target = broadcast_addr
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "255.255.255.255:9".to_owned());
        let packet = build_wol_magic_packet(mac);
        crate::ipc::run_blocking(move || {
            let socket = std::net::UdpSocket::bind("0.0.0.0:0").map_err(|error| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Wake-on-LAN socket bind failed: {error}"),
                )
            })?;
            socket.set_broadcast(true).map_err(|error| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Wake-on-LAN broadcast failed: {error}"),
                )
            })?;
            socket.send_to(&packet, &target).map_err(|error| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Wake-on-LAN send failed: {error}"),
                )
            })?;
            Ok(())
        })
        .await
    }

    async fn send_clipboard_text_checked(
        rd_session_id: String,
        text: String,
    ) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        let max_bytes = entry.session.max_clipboard_text_bytes();
        if text.len() > max_bytes {
            let message = viewer::clipboard_oversized_notice_message(max_bytes);
            entry.runtime.emit_notice("error", &message);
            return Err(rd_error(RD_INVALID_OPTIONS, message));
        }
        crate::ipc::run_blocking(move || {
            if !entry.session.clipboard_allowed().unwrap_or(false) {
                return Err(rd_error(
                    RD_PERMISSION_REQUIRED,
                    "The host does not allow clipboard sharing for this session",
                ));
            }
            entry
                .session
                .send_clipboard_text(text.clone())
                .map_err(|error| match error {
                    ferryx_rd_app::SessionError::PermissionDenied => rd_error(
                        RD_PERMISSION_REQUIRED,
                        "The host does not allow clipboard sharing for this session",
                    ),
                    ferryx_rd_app::SessionError::Oversized { limit, .. } => {
                        let message = viewer::clipboard_oversized_notice_message(limit);
                        entry.runtime.emit_notice("error", &message);
                        rd_error(RD_INVALID_OPTIONS, message)
                    }
                    other => rd_error(RD_CONNECT_FAILED, other.to_string()),
                })?;
            if let Some(bridge) = entry.shared.clipboard_bridge.lock().as_mut() {
                bridge.record_local_send(&text);
            }
            Ok(())
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_clipboard_send(
        rd_session_id: String,
        text: String,
    ) -> Result<(), IpcError> {
        send_clipboard_text_checked(rd_session_id, text).await
    }

    #[tauri::command]
    pub async fn cmd_rd_special_key(
        rd_session_id: String,
        action: RdSpecialKeyAction,
    ) -> Result<(), IpcError> {
        let entry = find_session(&rd_session_id)
            .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
        if action == RdSpecialKeyAction::CtrlAltDel {
            return crate::ipc::run_blocking(move || {
                let rx = entry.shared.begin_sas().map_err(|()| {
                    rd_error(
                        RD_CONNECT_FAILED,
                        "A Secure Attention (Ctrl+Alt+Del) request is already pending",
                    )
                })?;
                let request_id = match entry.session.request_secure_attention() {
                    Ok(id) => id,
                    Err(error) => {
                        entry.shared.clear_sas();
                        return Err(match error {
                            ferryx_rd_app::SessionError::Unsupported => rd_error(
                                RD_UNSUPPORTED,
                                "The remote host does not support Secure Attention (Ctrl+Alt+Del)",
                            ),
                            ferryx_rd_app::SessionError::PermissionDenied => rd_error(
                                RD_PERMISSION_REQUIRED,
                                "The host does not allow Secure Attention (Ctrl+Alt+Del)",
                            ),
                            ferryx_rd_app::SessionError::NotReady => rd_error(
                                RD_CONNECT_FAILED,
                                "The remote desktop session is not ready for Secure Attention (Ctrl+Alt+Del)",
                            ),
                            other => rd_error(RD_CONNECT_FAILED, other.to_string()),
                        });
                    }
                };
                entry.shared.bind_sas_request_id(request_id);
                match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                    Ok(ferryx_rd_proto::SecureAttentionResult::Accepted) => Ok(()),
                    Ok(ferryx_rd_proto::SecureAttentionResult::PermissionDenied) => Err(rd_error(
                        RD_PERMISSION_REQUIRED,
                        "The host does not allow Secure Attention (Ctrl+Alt+Del)",
                    )),
                    Ok(ferryx_rd_proto::SecureAttentionResult::Unsupported) => Err(rd_error(
                        RD_UNSUPPORTED,
                        "The remote host does not support Secure Attention (Ctrl+Alt+Del)",
                    )),
                    Ok(ferryx_rd_proto::SecureAttentionResult::Failed) => Err(rd_error(
                        RD_CONNECT_FAILED,
                        "The remote host failed to inject Secure Attention (Ctrl+Alt+Del)",
                    )),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        entry.shared.clear_sas();
                        entry.session.clear_pending_secure_attention(request_id);
                        Err(rd_error(
                            RD_CONNECT_FAILED,
                            "Timed out waiting for host Secure Attention (Ctrl+Alt+Del) response",
                        ))
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(rd_error(
                        RD_CONNECT_FAILED,
                        "The remote desktop session ended before Secure Attention completed",
                    )),
                }
            })
            .await;
        }
        let seq = wire::special_key_sequence(action)
            .ok_or_else(|| rd_error(RD_UNSUPPORTED, "Unsupported special key action"))?;
        // Bypass cross-OS Cmd/Ctrl remapping so toolbar Meta, Alt+Tab and Cmd+Tab always
        // send their literal keys. Lock is released before any async delay or I/O.
        let mapped: Vec<InputEvent> = {
            let mut mapper = entry.mapper.lock();
            seq.iter().flat_map(|ev| mapper.map_literal(ev)).collect()
        };
        if mapped.is_empty() {
            return Ok(());
        }
        let staged_chord = matches!(
            action,
            RdSpecialKeyAction::AltTab
                | RdSpecialKeyAction::CmdTab
                | RdSpecialKeyAction::CmdW
                | RdSpecialKeyAction::CmdT
                | RdSpecialKeyAction::CmdN
                | RdSpecialKeyAction::CtrlW
                | RdSpecialKeyAction::AltF4
        );
        if staged_chord {
            for (index, ev) in mapped.into_iter().enumerate() {
                if index > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                }
                let entry_step = Arc::clone(&entry);
                crate::ipc::run_blocking(move || {
                    entry_step
                        .session
                        .send_inputs(&[ev])
                        .map_err(map_input_session_error)
                })
                .await?;
            }
            return Ok(());
        }
        crate::ipc::run_blocking(move || {
            entry
                .session
                .send_inputs(&mapped)
                .map_err(map_input_session_error)
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_stream_options(
        rd_session_id: String,
        options: RdStreamOptions,
    ) -> Result<RdSessionMeta, IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        let shared = entry.shared.clone();
        if let Some(quality) = options.jpeg_quality {
            shared
                .jpeg_quality
                .store(u32::from(quality.clamp(30, 95)), Ordering::Relaxed);
        }
        if let Some(fps) = options.max_present_fps {
            // Zero removes the cap and follows the window refresh rate again.
            shared
                .max_present_fps
                .store(fps.min(240), Ordering::Relaxed);
        }
        if let Some(fps) = options.fps {
            // The controller reads its rate from the shared target, so a host-rate change
            // reconfigures the queue and asks for the new rate in one place.
            shared.apply_refresh(u32::from(fps));
        }
        let host_change = options.display_index.is_some()
            || options.scale_permille.is_some()
            || options.fps.is_some()
            || options.bitrate.is_some();
        let session = entry.session.clone();
        let meta = crate::ipc::run_blocking(move || {
            if host_change {
                let state = session
                    .stream_state()
                    .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))?;
                if !state.host_supports_stream_options {
                    if options.display_index.is_some() {
                        return Err(rd_error(
                            RD_UNSUPPORTED,
                            "The remote host does not support switching displays or stream options",
                        ));
                    }
                } else {
                    if let Some(display_index) = options.display_index {
                        if !state.displays.is_empty()
                            && !state.displays.iter().any(|d| d.index == display_index)
                        {
                            return Err(rd_error(
                                RD_NOT_FOUND,
                                format!("Display {display_index} is not available on the host"),
                            ));
                        }
                    }
                    {
                        // One controller owns the request ids, so a stream-option change
                        // never collides with a scale/refresh renegotiation.
                        let mut stream = shared.stream.lock();
                        if let Some(display_index) = options.display_index {
                            stream.set_display_override(Some(display_index));
                        }
                        if let Some(scale) = options.scale_permille {
                            stream.set_scale_permille(scale.clamp(250, 1000));
                        }
                        if let Some(bitrate) = options.bitrate {
                            stream.set_bitrate(bitrate);
                        }
                    }
                    if let Some(bitrate) = options.bitrate {
                        let (abr_min, abr_max) = viewer::abr_bounds_for(bitrate);
                        if let Err(error) = session.configure_abr(abr_min, abr_max) {
                            tracing::debug!(%error, "remote desktop ABR bounds rejected");
                        }
                    }
                    viewer::send_stream_options(&session, &shared, false);
                    let _ = session.send_control(ControlMessage::RequestKeyFrame);
                }
            }
            let meta = entry.runtime.emit_meta(&entry.session);
            Ok(meta)
        })
        .await?;
        Ok(meta)
    }

    #[tauri::command]
    pub async fn cmd_rd_send_clipboard(
        rd_session_id: String,
        text: String,
    ) -> Result<(), IpcError> {
        send_clipboard_text_checked(rd_session_id, text).await
    }

    #[tauri::command]
    pub async fn cmd_rd_set_audio_muted(
        rd_session_id: String,
        muted: bool,
    ) -> Result<bool, IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        let (active, underruns, drops) = {
            // Mute is the same knob `cmd_rd_set_audio` turns; only the volume is kept.
            let mut audio = entry.shared.audio.lock();
            let volume = audio.volume();
            audio.set_audio(muted, volume);
            audio.stats()
        };
        entry
            .shared
            .telemetry
            .lock()
            .set_audio_stats(active, underruns, drops);
        entry.runtime.emit_meta(&entry.session);
        Ok(muted)
    }

    /// Switches a host display to `mode`, or back to its original mode when `mode` is absent.
    /// The host answers asynchronously; the meta carries the new modes or the refusal.
    #[tauri::command]
    pub async fn cmd_rd_set_display_mode(
        rd_session_id: String,
        display_index: u8,
        mode: Option<RdDisplayMode>,
    ) -> Result<(), IpcError> {
        static NEXT_REQUEST_ID: AtomicU32 = AtomicU32::new(1);
        let entry = session_or_not_found(&rd_session_id)?;
        crate::ipc::run_blocking(move || {
            let state = entry
                .session
                .stream_state()
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))?;
            if !state
                .display_modes
                .iter()
                .any(|list| list.display_index == display_index)
            {
                return Err(rd_error(
                    RD_UNSUPPORTED,
                    "The remote host cannot change this display's resolution",
                ));
            }
            entry
                .session
                .request_display_mode(DisplayModeRequest {
                    request_id: NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
                    display_index,
                    mode: mode.map_or(DisplayMode::RESTORE, Into::into),
                })
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_request_keyframe(rd_session_id: String) -> Result<(), IpcError> {
        let entry = find_session(&rd_session_id)
            .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
        crate::ipc::run_blocking(move || {
            entry
                .session
                .send_control(ControlMessage::RequestKeyFrame)
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_surface_attach<R: tauri::Runtime>(
        window: tauri::Window<R>,
        rd_session_id: String,
        bounds: RdLogicalBounds,
    ) -> Result<RdSurfaceAttachResponse, IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        // Surface creation dispatches synchronously to the UI thread on macOS and Windows.
        let target = window;
        let created = crate::ipc::run_blocking(move || {
            Ok(RdNativeSurface::new(&target).map(|mut surface| {
                surface.update_bounds(Some(bounds.into()), true);
                surface
            }))
        })
        .await?;
        match created {
            Ok(surface) => {
                entry.shared.attach_surface(surface);
                entry.shared.telemetry.lock().set_present_backend("wgpu");
                Ok(RdSurfaceAttachResponse {
                    backend: "wgpu".into(),
                    reason: None,
                })
            }
            Err(error) => {
                tracing::info!(%error, "remote desktop native surface unavailable; using canvas");
                entry
                    .shared
                    .telemetry
                    .lock()
                    .set_present_backend("canvas2d");
                Ok(RdSurfaceAttachResponse {
                    backend: "canvas2d".into(),
                    reason: Some(error.to_string()),
                })
            }
        }
    }

    #[tauri::command]
    pub async fn cmd_rd_surface_update_bounds(
        rd_session_id: String,
        bounds: Option<RdLogicalBounds>,
        visible: bool,
    ) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        // The decode thread holds the slot lock through present, and configure is a
        // swapchain rebuild; neither may stall an async runtime worker.
        crate::ipc::run_blocking(move || {
            let mut slot = entry.shared.surface_slot.lock();
            if let Some(surface) = slot.surface.as_mut() {
                surface.update_bounds(bounds.map(Into::into), visible);
            }
            Ok(())
        })
        .await
    }

    #[tauri::command]
    pub async fn cmd_rd_surface_detach(rd_session_id: String) -> Result<(), IpcError> {
        let entry = session_or_not_found(&rd_session_id)?;
        // Releasing the native target may wait on UI-thread teardown; idempotent.
        crate::ipc::run_blocking(move || {
            entry.shared.detach_surface();
            Ok(())
        })
        .await
    }

    /// Sanitizes an uploaded filename into a single ASCII-safe basename so POSIX and Windows
    /// remote paste upload paths reject traversal and shell metacharacters.
    fn sanitize_rd_file_name(raw: &str) -> String {
        let base = raw
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches('.');
        let mut cleaned: String = base
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        while cleaned.contains("..") {
            cleaned = cleaned.replace("..", ".");
        }
        cleaned = cleaned.trim_matches('.').to_owned();
        if cleaned.is_empty() {
            return format!("upload-{}.bin", &uuid::Uuid::new_v4().to_string()[..8]);
        }
        if cleaned.len() > 110 {
            cleaned.truncate(110);
        }
        cleaned
    }

    fn unique_rd_download_path(dir: &std::path::Path, remote_path: &str) -> PathBuf {
        let raw_name = remote_path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("remote-file")
            .trim();
        let safe_name: String = raw_name
            .chars()
            .map(|c| {
                if c == '/' || c == '\\' || c == '\0' || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let safe_name = safe_name.trim_start_matches('.');
        let safe_name = if safe_name.is_empty() {
            "remote-file"
        } else {
            safe_name
        };
        let initial = dir.join(safe_name);
        if !initial.exists() {
            return initial;
        }
        let stem = std::path::Path::new(safe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("remote-file");
        let ext = std::path::Path::new(safe_name)
            .extension()
            .and_then(|e| e.to_str());
        for idx in 1..=999 {
            let candidate = match ext {
                Some(e) => dir.join(format!("{stem}-{idx}.{e}")),
                None => dir.join(format!("{stem}-{idx}")),
            };
            if !candidate.exists() {
                return candidate;
            }
        }
        dir.join(format!("{stem}-{}", &uuid::Uuid::new_v4().to_string()[..8]))
    }

    #[tauri::command]
    pub async fn cmd_rd_send_clipboard_image<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        rd_session_id: String,
        png_base64: Option<String>,
    ) -> Result<usize, IpcError> {
        use base64::Engine as _;

        let entry = session_or_not_found(&rd_session_id)?;
        let raw_bytes = match png_base64 {
            Some(b64) if !b64.trim().is_empty() => base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|_| {
                    rd_error(
                        RD_INVALID_OPTIONS,
                        "Clipboard image payload is not valid base64",
                    )
                })?,
            _ => match crate::clipboard_image::read_clipboard_image_for_app(&app).await? {
                Some(image) => image.bytes,
                None => {
                    return Err(rd_error(
                        RD_INVALID_OPTIONS,
                        "No image found in the local clipboard",
                    ))
                }
            },
        };
        let png = crate::ipc::run_blocking(move || {
            crate::clipboard_image::ensure_png_bytes(&raw_bytes)
                .map_err(|msg| rd_error(RD_INVALID_OPTIONS, msg))
        })
        .await?;
        let byte_length = png.len();
        if byte_length > ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize {
            return Err(rd_error(
                RD_INVALID_OPTIONS,
                "The clipboard image exceeds the 8 MiB remote desktop limit",
            ));
        }
        crate::ipc::run_blocking(move || {
            entry
                .session
                .send_clipboard_image(&png)
                .map_err(|error| match error {
                    ferryx_rd_app::SessionError::Unsupported => rd_error(
                        RD_UNSUPPORTED,
                        "The remote host does not support clipboard images",
                    ),
                    ferryx_rd_app::SessionError::PermissionDenied => rd_error(
                        transport::RD_PERMISSION_REQUIRED,
                        "The host does not allow clipboard sharing",
                    ),
                    ferryx_rd_app::SessionError::InvalidClipboardImage => rd_error(
                        RD_INVALID_OPTIONS,
                        "The clipboard image is invalid or exceeds the 8 MiB limit",
                    ),
                    other => rd_error(RD_CONNECT_FAILED, other.to_string()),
                })?;
            if let Some(bridge) = entry.shared.clipboard_bridge.lock().as_mut() {
                bridge.record_local_image_send(&png);
            }
            Ok(())
        })
        .await?;
        Ok(byte_length)
    }

    #[tauri::command]
    pub async fn cmd_rd_copy_clipboard_image<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        png_base64: String,
    ) -> Result<(), IpcError> {
        use base64::Engine as _;

        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png_base64.trim())
            .map_err(|_| {
                rd_error(
                    RD_INVALID_OPTIONS,
                    "Clipboard image payload is not valid base64",
                )
            })?;
        let png = crate::ipc::run_blocking(move || {
            crate::clipboard_image::ensure_png_bytes(&bytes)
                .map_err(|msg| rd_error(RD_INVALID_OPTIONS, msg))
        })
        .await?;
        crate::clipboard_image::write_clipboard_image_png_for_app(&app, png).await
    }

    #[tauri::command]
    pub async fn cmd_rd_upload_file(
        daemon: tauri::State<'_, Arc<crate::daemon::client::DaemonClient>>,
        rd_session_id: String,
        file_name: String,
        data_base64: String,
    ) -> Result<RdUploadedFile, IpcError> {
        use base64::Engine as _;

        let entry = session_or_not_found(&rd_session_id)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_base64.trim())
            .map_err(|_| rd_error(RD_INVALID_OPTIONS, "Uploaded file data is not valid base64"))?;
        if bytes.is_empty() {
            return Err(rd_error(RD_INVALID_OPTIONS, "Cannot upload an empty file"));
        }
        if bytes.len() > crate::clipboard_image::MAX_REMOTE_DROP_FILE_BYTES {
            return Err(rd_error(
                RD_INVALID_OPTIONS,
                format!(
                    "File exceeds the {} MiB remote desktop upload limit",
                    crate::clipboard_image::MAX_REMOTE_DROP_FILE_BYTES / (1024 * 1024)
                ),
            ));
        }
        let safe_name = sanitize_rd_file_name(&file_name);
        let byte_length = bytes.len();
        let remote_path = match &entry.target {
            RdTransferTarget::Ssh(host) => {
                crate::ssh::direct::upload_temp_file(host, &safe_name, bytes).await?
            }
            RdTransferTarget::Paired { host_id, .. } => {
                let host =
                    crate::paired_host::upload::resolve_paired_host_by_id(&daemon, host_id).await?;
                crate::paired_host::upload::upload_temp_bytes_to_host(
                    &daemon,
                    &host,
                    &safe_name,
                    bytes,
                    |_| {},
                )
                .await?
            }
        };
        Ok(RdUploadedFile {
            remote_path,
            byte_length,
        })
    }

    #[tauri::command]
    pub async fn cmd_rd_download_file<R: tauri::Runtime>(
        app: tauri::AppHandle<R>,
        daemon: tauri::State<'_, Arc<crate::daemon::client::DaemonClient>>,
        rd_session_id: String,
        remote_path: String,
    ) -> Result<RdDownloadedFile, IpcError> {
        use tauri::Manager;

        let entry = session_or_not_found(&rd_session_id)?;
        let max_bytes = crate::ipc::remote_file::REMOTE_FILE_MAX_BYTES;
        let (resolved_remote_path, bytes) = match &entry.target {
            RdTransferTarget::Ssh(host) => {
                crate::ipc::remote_file::fetch_ssh_file_bytes(host, &remote_path, max_bytes).await?
            }
            RdTransferTarget::Paired {
                host_id,
                generation,
            } => {
                crate::paired_host::file_read::read_paired_file_bytes_by_host(
                    &daemon,
                    host_id,
                    *generation,
                    &remote_path,
                    max_bytes,
                )
                .await?
            }
        };
        let download_dir = app
            .path()
            .download_dir()
            .or_else(|_| app.path().app_cache_dir())
            .map_err(|err| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Could not resolve Downloads directory: {err}"),
                )
            })?;
        let byte_length = bytes.len();
        let remote_for_name = resolved_remote_path.clone();
        let local_path = crate::ipc::run_blocking(move || {
            std::fs::create_dir_all(&download_dir).map_err(|err| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Could not prepare Downloads directory: {err}"),
                )
            })?;
            let target = unique_rd_download_path(&download_dir, &remote_for_name);
            std::fs::write(&target, &bytes).map_err(|err| {
                rd_error(
                    RD_CONNECT_FAILED,
                    format!("Could not save downloaded file: {err}"),
                )
            })?;
            crate::ipc::remote_file::mark_downloaded(&target);
            Ok(target)
        })
        .await?;
        Ok(RdDownloadedFile {
            local_path: local_path.to_string_lossy().into_owned(),
            remote_path: resolved_remote_path,
            byte_length,
        })
    }

    #[tauri::command]
    pub async fn cmd_rd_disconnect(rd_session_id: String) -> Result<(), IpcError> {
        let entry = remove_session(&rd_session_id)
            .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
        // Joining the pipeline threads blocks; keep it off the async reactor.
        crate::ipc::run_blocking(move || {
            entry.shutdown();
            Ok(())
        })
        .await
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn assert_not_found(error: IpcError) {
            assert_eq!(
                error.code,
                crate::ipc::error::IpcErrorCode::Custom(RD_NOT_FOUND.to_owned())
            );
        }

        const MISSING: &str = "missing-rd-session";
        const BOUND: std::time::Duration = std::time::Duration::from_secs(10);

        /// A session of `page` with a microphone its host allows, and the signal its shutdown
        /// sends. No link is opened.
        fn session_of(
            page: &super::super::RdPage,
        ) -> (
            Arc<RdSession>,
            tokio::sync::watch::Receiver<bool>,
            crate::ipc::remote_desktop_mic::tests::FakeMic,
        ) {
            use crate::ipc::remote_desktop_mic::tests::{granted, uplink};

            let session_id = uuid::Uuid::new_v4().to_string();
            let mut config = SessionConfig::direct("127.0.0.1", "test");
            config.pairing_store_path = Some(PathBuf::from("unused-pairings.json"));
            let shared = viewer::ViewerShared::new(&session_id, 60, PlayoutMode::Immediate);
            let (mut mic, _host, device) = uplink(true);
            mic.on_status(granted(ferryx_rd_proto::MicSinkState::Ready));
            shared.mic.set_owner(page.clone());
            shared.mic.install(mic);
            let (bridge_stop, stopped) = tokio::sync::watch::channel(false);
            let entry = Arc::new(RdSession {
                session_id,
                page: page.clone(),
                session: ClientSession::new(config).unwrap(),
                target: RdTransferTarget::Paired {
                    host_id: "host".into(),
                    generation: Epoch(1),
                },
                mapper: Mutex::new(InputMapper::default()),
                runtime: Arc::new(ViewerRuntime::new(
                    "direct",
                    Channel::new(|_| Ok(())),
                    shared.clone(),
                )),
                stop: Arc::new(AtomicBool::new(false)),
                bridge_stop,
                shared,
                recv_thread: Mutex::new(None),
                input_tx: Mutex::new(None),
                input_thread: Mutex::new(None),
                capture_state: Mutex::new(None),
            });
            (entry, stopped, device)
        }

        fn is_microphone_there(entry: &RdSession) -> bool {
            super::super::mic::SWITCHBOARD
                .state(&entry.shared.mic)
                .is_some()
        }

        #[tokio::test]
        async fn a_new_page_ends_the_old_pages_sessions_and_a_late_cleanup_spares_its_own() {
            use super::super::mic::SWITCHBOARD;

            let state = super::super::RemoteDesktopState::default();
            let (old, mut old_stopped, device) = session_of(&state.page("ws-reloaded"));
            let (elsewhere, ..) = session_of(&state.page("ws-elsewhere"));
            register_session(&state, &old).unwrap();
            register_session(&state, &elsewhere).unwrap();
            SWITCHBOARD.set_enabled(&old.shared.mic, true).unwrap();
            old.shared
                .mic
                .with(|mic| mic.settle(std::time::Instant::now()));
            assert!(device.is_open());
            let device_closed = device.watch_close();

            state.end_page("ws-reloaded");

            device_closed
                .recv_timeout(BOUND)
                .expect("the old page's microphone closes");
            tokio::time::timeout(BOUND, old_stopped.wait_for(|stopped| *stopped))
                .await
                .expect("the old page's session ends")
                .unwrap();
            assert!(!has_live_session(&old.session_id));

            // The new page connects, and only then does a cleanup of the old one run.
            let new_page = state.page("ws-reloaded");
            let (new, new_stopped, _) = session_of(&new_page);
            register_session(&state, &new).unwrap();
            super::super::end_pages_before(&new_page);

            for kept in [&new, &elsewhere] {
                assert!(has_live_session(&kept.session_id));
                assert!(is_microphone_there(kept));
                remove_session(&kept.session_id);
            }
            assert!(!*new_stopped.borrow());
        }

        #[tokio::test]
        async fn a_session_whose_page_went_away_while_it_connected_is_refused_and_ended() {
            let state = super::super::RemoteDesktopState::default();
            let (late, mut stopped, _) = session_of(&state.page("ws-late"));
            state.end_page("ws-late");

            assert!(register_session(&state, &late).is_err());

            assert!(!has_live_session(&late.session_id));
            assert!(!is_microphone_there(&late));
            tokio::time::timeout(BOUND, stopped.wait_for(|stopped| *stopped))
                .await
                .expect("the session ends")
                .unwrap();
        }

        #[tokio::test]
        async fn a_capture_call_for_an_ended_session_leaves_the_windows_other_panes_alone() {
            let app = tauri::test::mock_app();
            app.manage(super::super::RemoteDesktopState::default());
            let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
                .build()
                .unwrap();
            let state = app.state::<super::super::RemoteDesktopState>();
            let page = state.page("main");
            let (other, ..) = session_of(&page);
            register_session(&state, &other).unwrap();
            let capture = |session_id: &str| {
                cmd_rd_set_input_capture(
                    window.as_ref().window(),
                    app.state(),
                    Some(session_id.to_owned()),
                    true,
                    true,
                )
            };
            capture(&other.session_id).await.unwrap();

            capture(MISSING).await.unwrap();

            assert!(state.is_window_capturing("main"));
            // Only a page change retires microphones.
            assert_eq!(state.page("main"), page);
            assert!(is_microphone_there(&other));
            remove_session(&other.session_id);
        }

        #[test]
        fn client_clipboard_toggle_is_optional_and_codec_is_validated() {
            let unchanged: RdStreamOptionsUpdate = serde_json::from_str("{}").unwrap();
            assert_eq!(unchanged.clipboard_enabled, None);
            let disabled: RdStreamOptionsUpdate =
                serde_json::from_str(r#"{"clipboardEnabled":false}"#).unwrap();
            assert_eq!(disabled.clipboard_enabled, Some(false));
            assert_eq!(parse_codec("h264").unwrap(), StreamCodecPreference::H264);
            assert_eq!(
                parse_codec("invalid").unwrap_err().code,
                crate::ipc::error::IpcErrorCode::Custom(RD_INVALID_OPTIONS.into())
            );
        }

        #[test]
        fn sanitize_rd_file_name_strips_paths_and_unsafe_chars() {
            assert_eq!(sanitize_rd_file_name("../../etc/passwd"), "passwd");
            assert_eq!(
                sanitize_rd_file_name("C:\\Users\\a\\my report (1).pdf"),
                "my_report__1_.pdf"
            );
            assert!(sanitize_rd_file_name("...").starts_with("upload-"));
            assert!(!sanitize_rd_file_name(".hidden.txt").starts_with('.'));
        }

        #[test]
        fn wol_mac_parsing_and_magic_packet_layout() {
            let mac = parse_mac_address("aa:bb:cc:dd:ee:ff").unwrap();
            assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
            assert_eq!(parse_mac_address("AA-BB-CC-DD-EE-FF").unwrap(), mac);
            assert_eq!(
                parse_mac_address("not-a-mac").unwrap_err().code,
                crate::ipc::error::IpcErrorCode::Custom(RD_INVALID_OPTIONS.into())
            );
            let packet = build_wol_magic_packet(mac);
            assert_eq!(&packet[..6], &[0xFF; 6]);
            for i in 0..16 {
                assert_eq!(&packet[6 + i * 6..6 + (i + 1) * 6], &mac);
            }
        }

        #[tokio::test]
        async fn unknown_sessions_report_rd_not_found() {
            assert_not_found(cmd_rd_stats(MISSING.into()).await.unwrap_err());
            assert_not_found(
                cmd_rd_set_options(MISSING.into(), RdStreamOptionsUpdate::default())
                    .await
                    .unwrap_err(),
            );
            assert_not_found(
                cmd_rd_set_audio(MISSING.into(), true, 0.5)
                    .await
                    .unwrap_err(),
            );
            assert_not_found(
                cmd_rd_set_audio_device(MISSING.into(), Some("Built-in".into()))
                    .await
                    .unwrap_err(),
            );
            assert_not_found(cmd_rd_set_mic(MISSING.into(), true).await.unwrap_err());
            assert_not_found(
                cmd_rd_set_mic_device(MISSING.into(), None)
                    .await
                    .unwrap_err(),
            );
            assert_not_found(
                cmd_rd_clipboard_send(MISSING.into(), "x".into())
                    .await
                    .unwrap_err(),
            );
            assert_not_found(
                cmd_rd_surface_update_bounds(MISSING.into(), None, false)
                    .await
                    .unwrap_err(),
            );
            assert_not_found(cmd_rd_surface_detach(MISSING.into()).await.unwrap_err());
        }

        #[tokio::test]
        async fn surface_attach_reports_rd_not_found_before_touching_the_window() {
            let app = tauri::test::mock_builder()
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .unwrap();
            let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
                .build()
                .unwrap();
            let bounds = RdLogicalBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
                scale_factor: 2.0,
            };
            assert_not_found(
                cmd_rd_surface_attach(window.as_ref().window(), MISSING.into(), bounds)
                    .await
                    .unwrap_err(),
            );
        }

        #[test]
        fn option_payloads_match_the_renderer_contract() {
            let connect: RdConnectOptions = serde_json::from_value(serde_json::json!({
                "playoutMode": "latest_wins",
                "scaleMode": "scale75",
                "viewportWidth": 1920,
                "viewportHeight": 1080,
                "audioMuted": true,
                "audioVolume": 0.25,
            }))
            .unwrap();
            assert_eq!(connect.playout_mode, Some(PlayoutMode::LatestWins));
            assert_eq!(connect.scale_mode, Some(RdScaleMode::Scale75));
            assert_eq!(
                (connect.viewport_width, connect.viewport_height),
                (Some(1920), Some(1080))
            );
            assert_eq!(
                (connect.audio_muted, connect.audio_volume),
                (Some(true), Some(0.25))
            );
            let empty: RdConnectOptions = serde_json::from_value(serde_json::json!({})).unwrap();
            assert!(empty.scale_mode.is_none());
            let update: RdStreamOptionsUpdate =
                serde_json::from_value(serde_json::json!({ "codec": "h264", "scaleMode": "fit" }))
                    .unwrap();
            assert_eq!(
                parse_codec(update.codec.as_deref().unwrap()).unwrap(),
                StreamCodecPreference::H264
            );
            assert!(parse_codec("vp9").is_err());
            let bounds: RdLogicalBounds = serde_json::from_value(serde_json::json!({
                "x": 1.0, "y": 2.0, "width": 3.0, "height": 4.0, "scaleFactor": 2.0,
            }))
            .unwrap();
            assert_eq!(bounds.scale_factor, 2.0);
            assert_eq!(
                serde_json::to_value(RdSurfaceAttachResponse {
                    backend: "canvas2d".into(),
                    reason: None
                })
                .unwrap(),
                serde_json::json!({ "backend": "canvas2d", "reason": null })
            );
        }
    }
}

#[cfg(feature = "remote-desktop")]
mod transport {
    //! Pairing over the paired-host secure transport and the loopback byte bridge.
    use std::net::SocketAddr;
    use std::sync::Arc;

    use base64::Engine as _;
    use bytes::Bytes;
    use ferryx_rd_app::PairingRecord;
    use futures_util::{SinkExt, StreamExt};
    use parking_lot::Mutex;
    use serde::Deserialize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::tungstenite::Message;

    use super::wire;
    use crate::ipc::error::{IpcError, IpcErrorCode};
    use crate::ipc::remote_desktop_stats::RdTelemetry;
    use crate::paired_host::client::{
        ClientError, MachineClient, RdBridgeTransport, RdStreamConnection, RemoteDesktopRoute,
    };
    use crate::paired_host::direct::datagram::{
        send_datagram_checked, DatagramChannelGuard, DatagramSendOutcome,
    };
    use crate::paired_host::direct_route::GLOBAL_DIRECT_ROUTES;
    use crate::paired_host::secure_http::PairedSocket;
    use crate::paired_host::service::PairedHostService;
    use crate::remote::remote_desktop::LAST_MESSAGES_WAIT;
    use crate::scoped_contracts::Epoch;

    /// `RdSessionStats::transport_mode` vocabulary.
    const TRANSPORT_QUIC_DATAGRAM: &str = "quic_datagram";
    const TRANSPORT_WS_DIRECT: &str = "ws_direct";
    const TRANSPORT_WS_RELAY: &str = "ws_relay";

    pub const RD_UNSUPPORTED: &str = "RD_UNSUPPORTED";
    pub const RD_HOST_OFFLINE: &str = "RD_HOST_OFFLINE";
    pub const RD_HOST_DISABLED: &str = "RD_HOST_DISABLED";
    pub const RD_PERMISSION_REQUIRED: &str = "RD_PERMISSION_REQUIRED";
    /// The stored pairing predates end-to-end keys, so the machine has to be added again.
    pub const RD_REPAIR_REQUIRED: &str = "RD_REPAIR_REQUIRED";
    pub const RD_NOT_FOUND: &str = "RD_NOT_FOUND";
    pub const RD_CONNECT_FAILED: &str = "RD_CONNECT_FAILED";
    pub const RD_HOST_START_FAILED: &str = "RD_HOST_START_FAILED";

    pub fn rd_error(code: &str, message: impl Into<String>) -> IpcError {
        IpcError::new(IpcErrorCode::Custom(code.to_owned()), message)
    }

    /// Maps a paired-host transport failure to the remote desktop error contract.
    pub fn map_client_error(error: &ClientError) -> IpcError {
        let status = error
            .machine_error
            .as_ref()
            .and_then(|machine| machine.details.get("httpStatus"))
            .and_then(serde_json::Value::as_u64);
        let (code, message) = match (error.code.as_str(), status) {
            ("HOST_UNAVAILABLE", _)
            | ("TIMEOUT", _)
            | ("MACHINE_SERVICE_UNAVAILABLE", _)
            | ("RATE_LIMITED", _) => (RD_HOST_OFFLINE, "The paired host is not reachable"),
            ("RD_HOST_UNAVAILABLE", _) => (
                RD_HOST_START_FAILED,
                "That machine's remote desktop host could not start",
            ),
            (_, Some(409)) => (
                RD_HOST_DISABLED,
                "Remote desktop hosting is off on that machine",
            ),
            ("NOT_FOUND", _) | ("PAIRED_HOST_CAPABILITY_UNAVAILABLE", _) => (
                RD_UNSUPPORTED,
                "That machine's Ferryx does not offer remote desktop",
            ),
            ("REPAIR_REQUIRED", _) => (
                RD_REPAIR_REQUIRED,
                crate::paired_host::service::ADD_AGAIN_MESSAGE,
            ),
            ("MACHINE_ACCESS_REQUIRED", _)
            | ("PERMISSION_DENIED", _)
            | ("UNAUTHORIZED", _)
            | ("PAIRED_HOST_STALE_GENERATION", _) => (
                RD_PERMISSION_REQUIRED,
                "Remote desktop needs a current Machine pairing with control access",
            ),
            _ => (RD_CONNECT_FAILED, "Remote desktop could not connect"),
        };
        rd_error(code, message).with_details(serde_json::json!({ "cause": error.code }))
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PairGrant {
        pairing_id: String,
        key_b64: String,
        host_name: String,
    }

    /// Builds the client pairing record from a `/remote-desktop/pair` response body.
    pub fn pairing_record(body: &[u8], now_unix_ms: u64) -> Result<PairingRecord, IpcError> {
        let invalid = || {
            rd_error(
                RD_CONNECT_FAILED,
                "The host sent an invalid remote desktop pairing",
            )
        };
        let grant: PairGrant = serde_json::from_slice(body).map_err(|_| invalid())?;
        let key = base64::engine::general_purpose::STANDARD
            .decode(grant.key_b64.trim())
            .map_err(|_| invalid())?;
        if grant.pairing_id.is_empty() || key.len() != 32 {
            return Err(invalid());
        }
        Ok(PairingRecord {
            id: grant.pairing_id,
            name: grant.host_name,
            key,
            added_at_unix_ms: now_unix_ms,
            last_endpoint: None,
            endpoint_aliases: Vec::new(),
            relay_url: None,
            relay_host_id: None,
            trust: ferryx_rd_proto::PairingTrust::Owner,
        })
    }

    async fn stopped(stop: &mut watch::Receiver<bool>) {
        while !*stop.borrow_and_update() {
            if stop.changed().await.is_err() {
                return;
            }
        }
    }

    /// Where the bridge reopens the host stream for a reconnect.
    pub struct StreamSource {
        pub client: Arc<MachineClient>,
        pub service: PairedHostService,
        pub host_id: String,
        pub generation: Epoch,
        pub on_route: Option<Arc<dyn Fn(RemoteDesktopRoute) + Send + Sync>>,
    }

    /// Most viewer datagrams that wait for the host stream while it takes no more. The oldest
    /// goes first: the newest microphone and pointer datagrams are the ones worth sending.
    const WAITING_DATAGRAMS: usize = 64;
    /// A datagram that waited this long is dropped, so a link that recovers does not get a burst
    /// of old audio.
    const DATAGRAM_MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

    /// Viewer datagrams on their way to a reliable host stream: bounded in number and in age.
    #[derive(Default)]
    struct FreshDatagrams {
        waiting: Mutex<std::collections::VecDeque<(tokio::time::Instant, Bytes)>>,
        added: tokio::sync::Notify,
    }

    impl FreshDatagrams {
        fn push(&self, payload: Bytes) {
            let mut waiting = self.waiting.lock();
            if waiting.len() == WAITING_DATAGRAMS {
                waiting.pop_front();
            }
            waiting.push_back((tokio::time::Instant::now(), payload));
            self.added.notify_one();
        }

        /// The oldest datagram that is still fresh. Cancel safe.
        async fn next(&self) -> Bytes {
            loop {
                {
                    let mut waiting = self.waiting.lock();
                    while let Some((since, payload)) = waiting.pop_front() {
                        if since.elapsed() < DATAGRAM_MAX_WAIT {
                            return payload;
                        }
                    }
                }
                self.added.notified().await;
            }
        }
    }

    /// Takes the viewer's datagrams off the loopback socket as they come, so none of them ages
    /// unseen in the socket's own buffer. `send_now` answers whether it sent one; the others
    /// wait in `waiting`. Never returns.
    async fn collect_datagrams(
        udp: &UdpSocket,
        udp_peer: &Mutex<Option<SocketAddr>>,
        waiting: &FreshDatagrams,
        send_now: impl Fn(&[u8]) -> bool,
    ) -> std::convert::Infallible {
        let mut buf = vec![0_u8; 64 * 1024];
        loop {
            match udp.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    *udp_peer.lock() = Some(from);
                    if !send_now(&buf[..n]) {
                        waiting.push(Bytes::copy_from_slice(&buf[..n]));
                    }
                }
                // Windows reports an earlier send to a closed port here; the session goes on.
                Err(error) => {
                    tracing::debug!(%error, "remote desktop bridge: loopback UDP receive")
                }
            }
        }
    }

    /// Hands one host datagram to the viewer's UDP socket, if it is known yet.
    async fn deliver_datagram(
        udp: &UdpSocket,
        udp_peer: &Mutex<Option<SocketAddr>>,
        payload: &[u8],
    ) {
        let peer = *udp_peer.lock();
        if let Some(peer) = peer {
            let _ = udp.send_to(payload, peer).await;
        }
    }

    /// How long the end of a `pump` waits for the host stream to take the close frame.
    const CLOSE_FRAME_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// Why one `pump` ended.
    enum PumpEnd {
        Stop,
        /// The viewer closed its loopback TCP; the host stream still takes a close frame.
        Viewer,
        HostStream,
    }

    async fn recv_datagram(rx: &mut Option<mpsc::Receiver<Bytes>>) -> Option<Bytes> {
        match rx {
            Some(rx) => rx.recv().await,
            None => std::future::pending::<Option<Bytes>>().await,
        }
    }

    /// This `pump`'s view of the direct QUIC datagram path: the channel it registered and
    /// the connection that carries it. All four fields are `None`/unset on the WS paths.
    struct DatagramArm {
        rx: Option<mpsc::Receiver<Bytes>>,
        /// Held only so the channel is deregistered when this `pump` returns.
        _guard: Option<DatagramChannelGuard>,
        connection: Option<quinn::Connection>,
        channel_id: u64,
    }

    impl DatagramArm {
        /// Registers the stream's channel id on the live direct route, if there is one.
        fn open(host_id: &str, transport: RdBridgeTransport) -> Self {
            if let RdBridgeTransport::Direct {
                epoch,
                dgram_channel_id: Some(channel_id),
            } = transport
            {
                if let Some(peer) = GLOBAL_DIRECT_ROUTES.datagram_handle(host_id, epoch) {
                    let (rx, guard) = peer.mux.register(channel_id);
                    return Self {
                        rx: Some(rx),
                        _guard: Some(guard),
                        connection: Some(peer.connection),
                        channel_id,
                    };
                }
            }
            Self {
                rx: None,
                _guard: None,
                connection: None,
                channel_id: 0,
            }
        }

        fn is_open(&self) -> bool {
            self.connection.is_some()
        }

        /// Sends one loopback UDP payload as a QUIC datagram. `false` means the caller must
        /// use the reliable `CHANNEL_UDP` WebSocket frame for this packet.
        fn send(&self, payload: &[u8]) -> bool {
            if !self.is_open() {
                return false;
            }
            self.connection.as_ref().is_some_and(|connection| {
                send_datagram_checked(connection, self.channel_id, payload)
                    == DatagramSendOutcome::Sent
            })
        }
    }

    /// Serves the loopback endpoint `ClientSession` connects to. Every accepted TCP
    /// connection rides its own host stream socket (the first one is opened by the
    /// command so it can report errors); the session's UDP socket is whichever peer last
    /// sent a datagram. Runs until `stop` is set.
    ///
    /// Kept for callers that already hold a bare socket (the live test dials the stream
    /// itself); production uses [`start_bridge`], which also carries the transport.
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn run_bridge(
        listener: TcpListener,
        udp: UdpSocket,
        first: PairedSocket,
        source: StreamSource,
        stop: watch::Receiver<bool>,
    ) {
        // The caller dialled this socket itself and did not report a transport; the WS path
        // is the honest reading (and the only one the live test takes).
        let first = RdStreamConnection {
            socket: first,
            transport: RdBridgeTransport::Relay,
        };
        run_bridge_with(listener, udp, first, source, stop, None).await;
    }

    /// [`run_bridge`] with the transport the first stream was opened on, plus the shared
    /// telemetry that reports `transport_mode` on every `pump` (re)start.
    pub const SSH_HOST_PREFIX: &str = "ssh:";

    pub struct SshRdStream {
        pub child: tokio::process::Child,
        pub stdin: tokio::process::ChildStdin,
        pub stdout: tokio::io::BufReader<tokio::process::ChildStdout>,
        pub _lease: Option<crate::ssh::master::MasterLease>,
    }

    pub struct OpenedSshRdBridge {
        pub pairing: PairingRecord,
        pub stream: SshRdStream,
    }

    pub enum BridgeKind {
        Paired {
            first: RdStreamConnection,
            client: Arc<MachineClient>,
            service: PairedHostService,
            host_id: String,
            generation: Epoch,
        },
        Ssh {
            first: SshRdStream,
            host: crate::ssh::SshHost,
        },
    }

    pub fn parse_ssh_bridge_header(
        line: &str,
        now_unix_ms: u64,
    ) -> Result<PairingRecord, IpcError> {
        let value: serde_json::Value = serde_json::from_str(line.trim()).map_err(|error| {
            rd_error(
                RD_CONNECT_FAILED,
                format!("Remote SSH rd-bridge sent an unreadable header: {error}"),
            )
        })?;
        if let Some(error) = value.get("error") {
            let code = error
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or(RD_HOST_OFFLINE);
            let message = error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Remote desktop bridge failed on the SSH host");
            return Err(rd_error(code, message));
        }
        pairing_record(line.trim().as_bytes(), now_unix_ms)
    }

    /// The installed macOS app is tried first: the app updates itself on every release, while a
    /// `ferryx-cli` on PATH or in `~/.local/bin` can be a copy from months ago whose bridge does
    /// not survive a reconnect (a 2026.1127.2 copy there dropped every SSH session within seconds).
    const POSIX_RD_BRIDGE_CMD: &str =
        "for b in /Applications/Ferryx.app/Contents/MacOS/ferryx-cli \"$HOME/Applications/Ferryx.app/Contents/MacOS/ferryx-cli\" ferryx-cli \"$HOME/.local/bin/ferryx-cli\" /usr/local/bin/ferryx-cli /Applications/Ferryx.app/Contents/MacOS/ferryx; do command -v \"$b\" >/dev/null 2>&1 && exec \"$b\" rd-bridge; [ -x \"$b\" ] && exec \"$b\" rd-bridge; done; printf '%s\\n' '{\"error\":{\"code\":\"RD_HOST_OFFLINE\",\"message\":\"Ferryx is not installed on this SSH host\"}}'; exit 127";

    /// Mirror `POSIX_RD_BRIDGE_CMD`: try the self-updating app install directory ahead of `PATH`
    /// and standalone `bin` directories so a stale `ferryx-cli.exe` does not hijack `rd-bridge`.
    const WINDOWS_RD_BRIDGE_SCRIPT: &str = concat!(
        "$installed = @(",
        "(Join-Path $env:LOCALAPPDATA 'Ferryx\\ferryx-cli.exe'), ",
        "(Join-Path $env:LOCALAPPDATA 'Ferryx\\ferryx.exe'), ",
        "(Join-Path $env:ProgramFiles 'Ferryx\\ferryx-cli.exe'), ",
        "(Join-Path $env:ProgramFiles 'Ferryx\\ferryx.exe')",
        "); ",
        "$candidates = @(",
        "(Join-Path $env:LOCALAPPDATA 'Ferryx\\bin\\ferryx-cli.exe'), ",
        "(Join-Path $env:USERPROFILE '.local\\bin\\ferryx-cli.exe'), ",
        "(Join-Path $env:LOCALAPPDATA 'Microsoft\\WindowsApps\\ferryx.exe')",
        "); ",
        "$bin = $null; ",
        "foreach ($p in $installed) { if ($p -and (Test-Path -LiteralPath $p)) { $bin = $p; break } }; ",
        "if (-not $bin) { ",
        "  foreach ($name in @('ferryx-cli.exe', 'ferryx-cli', 'ferryx.exe', 'ferryx')) { ",
        "    $cmd = Get-Command $name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1; ",
        "    if ($cmd -and $cmd.Source) { $bin = $cmd.Source; break } ",
        "  } ",
        "}; ",
        "if (-not $bin) { ",
        "  foreach ($p in $candidates) { if ($p -and (Test-Path -LiteralPath $p)) { $bin = $p; break } } ",
        "}; ",
        "if (-not $bin) { ",
        "  [Console]::Out.WriteLine('{\"error\":{\"code\":\"RD_HOST_OFFLINE\",\"message\":\"Ferryx is not installed on this SSH host\"}}'); ",
        "  exit 127 ",
        "}; ",
        "$psi = New-Object System.Diagnostics.ProcessStartInfo; ",
        "$psi.FileName = $bin; ",
        "$psi.Arguments = 'rd-bridge'; ",
        "$psi.UseShellExecute = $false; ",
        "$child = [System.Diagnostics.Process]::Start($psi); ",
        "$child.WaitForExit(); ",
        "exit $child.ExitCode"
    );

    pub(crate) fn ssh_rd_bridge_remote_command(
        env: Option<&crate::ssh::runtime::RemoteEnvironment>,
    ) -> String {
        match env {
            Some(env) if env.platform == crate::ssh::runtime::RemotePlatform::Windows => {
                env.executor.command(WINDOWS_RD_BRIDGE_SCRIPT)
            }
            _ => POSIX_RD_BRIDGE_CMD.to_owned(),
        }
    }

    pub(crate) fn ssh_rd_bridge_args(
        host: &crate::ssh::SshHost,
        master_socket: Option<&std::path::Path>,
        env: Option<&crate::ssh::runtime::RemoteEnvironment>,
    ) -> Vec<String> {
        let mut args = match master_socket {
            Some(socket) => crate::ssh::master::client_reuse_args(socket),
            None => Vec::new(),
        };
        args.extend([
            "-T".to_owned(),
            "-o".to_owned(),
            "BatchMode=yes".to_owned(),
            "-o".to_owned(),
            "ConnectTimeout=10".to_owned(),
            "-o".to_owned(),
            "ServerAliveInterval=15".to_owned(),
            "-o".to_owned(),
            "ServerAliveCountMax=3".to_owned(),
            "-o".to_owned(),
            "ClearAllForwardings=yes".to_owned(),
        ]);
        if let Some(port) = host.port {
            args.push("-p".to_owned());
            args.push(port.to_string());
        }
        if let Some(identity) = &host.identity_file {
            if !identity.trim().is_empty() {
                args.push("-i".to_owned());
                args.push(identity.clone());
            }
        }
        if let Some(jump) = &host.jump_host {
            if !jump.trim().is_empty() {
                args.push("-J".to_owned());
                args.push(jump.clone());
            }
        }
        args.push(host.target());
        args.push(ssh_rd_bridge_remote_command(env));
        args
    }

    pub async fn open_ssh_rd_bridge(
        host: &crate::ssh::SshHost,
        now_unix_ms: u64,
    ) -> Result<OpenedSshRdBridge, IpcError> {
        use tokio::io::AsyncBufReadExt as _;
        let program = crate::ssh::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_owned());
        let env = crate::ssh::runtime::detect(host).await.ok();
        let lease = crate::ssh::master::acquire(host).await.ok().flatten();
        let args = ssh_rd_bridge_args(host, lease.as_ref().map(|held| held.socket()), env.as_ref());
        let mut cmd = tokio::process::Command::new(&program);
        cmd.args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().map_err(|error| {
            rd_error(
                RD_CONNECT_FAILED,
                format!("Could not start SSH tunnel: {error}"),
            )
        })?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill().await;
            return Err(rd_error(RD_CONNECT_FAILED, "SSH bridge stdin unavailable"));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill().await;
            return Err(rd_error(RD_CONNECT_FAILED, "SSH bridge stdout unavailable"));
        };
        let mut reader = tokio::io::BufReader::new(stdout);
        let mut line = String::new();
        let read_result = tokio::time::timeout(
            std::time::Duration::from_secs(50),
            reader.read_line(&mut line),
        )
        .await;
        match read_result {
            Ok(Ok(0)) => {
                let _ = child.kill().await;
                crate::ssh::runtime::invalidate(host);
                return Err(rd_error(
                    RD_HOST_OFFLINE,
                    "SSH host closed before sending remote desktop pairing header",
                ));
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                let _ = child.kill().await;
                crate::ssh::runtime::invalidate(host);
                return Err(rd_error(
                    RD_CONNECT_FAILED,
                    format!("Reading SSH bridge header failed: {error}"),
                ));
            }
            Err(_) => {
                let _ = child.kill().await;
                crate::ssh::runtime::invalidate(host);
                return Err(rd_error(
                    RD_CONNECT_FAILED,
                    "Timed out waiting for SSH remote desktop bridge",
                ));
            }
        }
        let pairing = match parse_ssh_bridge_header(&line, now_unix_ms) {
            Ok(pairing) => pairing,
            Err(error) => {
                let _ = child.kill().await;
                if matches!(&error.code, crate::ipc::error::IpcErrorCode::Custom(code) if code == RD_CONNECT_FAILED)
                {
                    crate::ssh::runtime::invalidate(host);
                }
                return Err(error);
            }
        };
        Ok(OpenedSshRdBridge {
            pairing,
            stream: SshRdStream {
                child,
                stdin,
                stdout: reader,
                _lease: lease,
            },
        })
    }

    fn transport_now_unix_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Moves framed TCP/UDP bytes between one loopback viewer connection and one SSH stdio
    /// bridge. Framed reads run in a dedicated task so `tokio::select!` never cancels a
    /// partial frame read. Returns `true` when `stop` ended the session.
    async fn pump_ssh_stdio<R, W>(
        tcp: TcpStream,
        udp: &UdpSocket,
        udp_peer: &mut Option<SocketAddr>,
        mut input: R,
        mut output: W,
        stop: &mut watch::Receiver<bool>,
    ) -> bool
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin,
    {
        use crate::remote::remote_desktop::{read_stdio_frame, write_stdio_frame, StreamChannel};
        let _ = tcp.set_nodelay(true);
        let (mut tcp_read, mut tcp_write) = tcp.into_split();
        let (in_tx, mut in_rx) =
            tokio::sync::mpsc::channel::<std::io::Result<(StreamChannel, Vec<u8>)>>(64);
        let reader_task = ferryx_foundation::task::spawn(async move {
            loop {
                match read_stdio_frame(&mut input).await {
                    Ok(Some(frame)) => {
                        if in_tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = in_tx.send(Err(error)).await;
                        break;
                    }
                }
            }
        });
        let viewer_udp = Mutex::new(*udp_peer);
        let waiting = FreshDatagrams::default();
        let to_host = async {
            let mut tcp_buf = vec![0_u8; wire::MAX_TCP_CHUNK];
            loop {
                let sent = tokio::select! {
                    read = tcp_read.read(&mut tcp_buf) => match read {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            write_stdio_frame(&mut output, StreamChannel::Tcp, &tcp_buf[..n]).await
                        }
                    },
                    payload = waiting.next() => {
                        write_stdio_frame(&mut output, StreamChannel::Udp, &payload).await
                    }
                };
                if sent.is_err() {
                    tokio::time::sleep(LAST_MESSAGES_WAIT).await;
                    return;
                }
            }
        };
        let to_viewer = async {
            while let Some(Ok((channel, payload))) = in_rx.recv().await {
                match channel {
                    StreamChannel::Tcp => {
                        if tcp_write.write_all(&payload).await.is_err() {
                            return;
                        }
                    }
                    StreamChannel::Udp => deliver_datagram(udp, &viewer_udp, &payload).await,
                }
            }
        };
        // Not `biased`: whichever direction is polled first may use up the task's turn.
        let ended_by_stop = tokio::select! {
            _ = stopped(stop) => true,
            _ = to_host => false,
            _ = to_viewer => false,
            never = collect_datagrams(udp, &viewer_udp, &waiting, |_| false) => match never {},
        };
        *udp_peer = viewer_udp.into_inner();
        reader_task.abort();
        ended_by_stop
    }

    async fn run_ssh_stdio_bridge_with<R, W, G, Reopen, ReopenFut, Cleanup, CleanupFut>(
        listener: TcpListener,
        udp: UdpSocket,
        first: (R, W, G),
        mut reopen: Reopen,
        mut cleanup: Cleanup,
        mut stop: watch::Receiver<bool>,
        telemetry: Option<Arc<Mutex<RdTelemetry>>>,
    ) where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
        W: tokio::io::AsyncWrite + Unpin,
        Reopen: FnMut() -> ReopenFut,
        ReopenFut: std::future::Future<Output = Result<(R, W, G), IpcError>>,
        Cleanup: FnMut(G) -> CleanupFut,
        CleanupFut: std::future::Future<Output = ()>,
    {
        if let Some(telemetry) = &telemetry {
            telemetry.lock().set_transport_mode(TRANSPORT_WS_DIRECT);
        }
        let mut next_stream = Some(first);
        let mut udp_peer: Option<SocketAddr> = None;
        let mut udp_buf = vec![0_u8; 64 * 1024];
        loop {
            let tcp = tokio::select! {
                biased;
                _ = stopped(&mut stop) => {
                    if let Some((_, _, guard)) = next_stream.take() {
                        cleanup(guard).await;
                    }
                    return;
                }
                accepted = listener.accept() => match accepted {
                    Ok((tcp, _)) => tcp,
                    Err(error) => {
                        tracing::warn!(%error, "remote desktop SSH loopback listener failed");
                        if let Some((_, _, guard)) = next_stream.take() {
                            cleanup(guard).await;
                        }
                        return;
                    }
                },
                received = udp.recv_from(&mut udp_buf) => {
                    if let Ok((_, from)) = received {
                        udp_peer = Some(from);
                    }
                    continue;
                }
            };
            let (input, output, guard) = match next_stream.take() {
                Some(stream) => stream,
                None => {
                    let reopened = tokio::select! {
                        biased;
                        _ = stopped(&mut stop) => return,
                        opened = reopen() => opened,
                    };
                    match reopened {
                        Ok(stream) => stream,
                        Err(error) => {
                            tracing::debug!(?error, "remote desktop SSH bridge reopen failed");
                            continue;
                        }
                    }
                }
            };
            let ended = pump_ssh_stdio(tcp, &udp, &mut udp_peer, input, output, &mut stop).await;
            cleanup(guard).await;
            if ended {
                return;
            }
        }
    }

    pub async fn start_ssh_stdio_bridge(
        listener: TcpListener,
        udp: UdpSocket,
        first: SshRdStream,
        host: crate::ssh::SshHost,
        stop: watch::Receiver<bool>,
        telemetry: Option<Arc<Mutex<RdTelemetry>>>,
    ) {
        let first_parts = (first.stdout, first.stdin, (first.child, first._lease));
        run_ssh_stdio_bridge_with(
            listener,
            udp,
            first_parts,
            move || {
                let host = host.clone();
                async move {
                    let opened = open_ssh_rd_bridge(&host, transport_now_unix_ms()).await?;
                    Ok((
                        opened.stream.stdout,
                        opened.stream.stdin,
                        (opened.stream.child, opened.stream._lease),
                    ))
                }
            },
            |(mut child, lease)| async move {
                let _ = child.kill().await;
                drop(lease);
            },
            stop,
            telemetry,
        )
        .await;
    }

    pub async fn start_bridge(
        listener: TcpListener,
        udp: UdpSocket,
        first: RdStreamConnection,
        source: StreamSource,
        stop: watch::Receiver<bool>,
        telemetry: Option<Arc<Mutex<RdTelemetry>>>,
    ) {
        run_bridge_with(listener, udp, first, source, stop, telemetry).await;
    }

    async fn run_bridge_with(
        listener: TcpListener,
        udp: UdpSocket,
        first: RdStreamConnection,
        source: StreamSource,
        mut stop: watch::Receiver<bool>,
        telemetry: Option<Arc<Mutex<RdTelemetry>>>,
    ) {
        let mut next_connection = Some(first);
        let mut udp_peer: Option<SocketAddr> = None;
        let mut udp_buf = vec![0_u8; 64 * 1024];
        loop {
            let tcp = tokio::select! {
                biased;
                _ = stopped(&mut stop) => return,
                accepted = listener.accept() => match accepted {
                    Ok((tcp, _)) => tcp,
                    Err(error) => {
                        tracing::warn!(%error, "remote desktop loopback listener failed");
                        return;
                    }
                },
                received = udp.recv_from(&mut udp_buf) => {
                    if let Ok((_, from)) = received {
                        udp_peer = Some(from);
                    }
                    continue;
                }
            };
            let connection = match next_connection.take() {
                Some(connection) => connection,
                None => {
                    let opened = tokio::select! {
                        biased;
                        _ = stopped(&mut stop) => return,
                        opened = source.client.remote_desktop_stream_with_transport(
                            &source.service,
                            source.host_id.clone(),
                            source.generation,
                        ) => opened,
                    };
                    match opened {
                        Ok(connection) => {
                            // A reopen can land on a different route (direct adapter lost or
                            // regained), so the meta is restated for the renderer.
                            if let Some(on_route) = &source.on_route {
                                on_route(connection.transport.route());
                            }
                            connection
                        }
                        Err(error) => {
                            // Dropping the connection lets the session's reconnect retry.
                            tracing::warn!(
                                host_id = %source.host_id,
                                code = %error.code,
                                "remote desktop stream reopen failed"
                            );
                            continue;
                        }
                    }
                }
            };
            let ended = pump(
                tcp,
                connection,
                &udp,
                &mut udp_peer,
                &mut stop,
                &source.host_id,
                telemetry.as_ref(),
            )
            .await;
            if ended {
                return;
            }
        }
    }

    /// Moves bytes between one loopback TCP connection, the UDP socket and one stream
    /// socket. Returns true when `stop` ended it.
    ///
    /// Datagram registration is per invocation: `run_bridge_with` opens a fresh host stream
    /// on every reconnect, so this `pump` registers the channel id of *its* stream and the
    /// guard deregisters it when this `pump` returns.
    ///
    /// Each direction is a future of its own: video that never pauses, or a side that takes no
    /// more bytes, must not hold up the other direction. The microphone, input and the keepalive
    /// share the way to the host.
    async fn pump(
        tcp: TcpStream,
        connection: RdStreamConnection,
        udp: &UdpSocket,
        udp_peer: &mut Option<SocketAddr>,
        stop: &mut watch::Receiver<bool>,
        host_id: &str,
        telemetry: Option<&Arc<Mutex<RdTelemetry>>>,
    ) -> bool {
        let _ = tcp.set_nodelay(true);
        let RdStreamConnection { socket, transport } = connection;
        let (mut tcp_read, mut tcp_write) = tcp.into_split();
        let (mut ws_tx, mut ws_rx) = socket.split();

        let mut arm = DatagramArm::open(host_id, transport);
        let mode = match (transport, arm.is_open()) {
            (_, true) => TRANSPORT_QUIC_DATAGRAM,
            (RdBridgeTransport::Direct { .. }, false) => TRANSPORT_WS_DIRECT,
            (RdBridgeTransport::Relay, false) => TRANSPORT_WS_RELAY,
        };
        if let Some(telemetry) = telemetry {
            telemetry.lock().set_transport_mode(mode);
        }

        let mut datagrams = arm.rx.take();
        let viewer_udp = Mutex::new(*udp_peer);
        let waiting = FreshDatagrams::default();
        let to_host = async {
            let mut tcp_buf = vec![0_u8; wire::MAX_TCP_CHUNK];
            loop {
                let (channel, frame) = tokio::select! {
                    read = tcp_read.read(&mut tcp_buf) => match read {
                        Ok(0) => {
                            tracing::info!(
                                host_id,
                                mode,
                                "remote desktop bridge: viewer closed loopback TCP"
                            );
                            return PumpEnd::Viewer;
                        }
                        Err(error) => {
                            tracing::warn!(
                                host_id,
                                mode,
                                %error,
                                "remote desktop bridge: loopback TCP read failed"
                            );
                            return PumpEnd::Viewer;
                        }
                        Ok(n) => (
                            "TCP",
                            wire::encode_bridge_frame(wire::BRIDGE_TCP, &tcp_buf[..n]),
                        ),
                    },
                    payload = waiting.next() => {
                        ("UDP", wire::encode_bridge_frame(wire::BRIDGE_UDP, &payload))
                    }
                };
                if let Err(error) = ws_tx.send(Message::Binary(frame.into())).await {
                    tracing::warn!(
                        host_id,
                        mode,
                        channel,
                        %error,
                        "remote desktop bridge: host stream send failed"
                    );
                    tokio::time::sleep(LAST_MESSAGES_WAIT).await;
                    return PumpEnd::HostStream;
                }
            }
        };
        let to_viewer = async {
            loop {
                let message = tokio::select! {
                    datagram = recv_datagram(&mut datagrams) => {
                        match datagram {
                            Some(payload) => deliver_datagram(udp, &viewer_udp, &payload).await,
                            // The QUIC connection ended: keep the session on the WebSocket path
                            // instead of tearing down a stream that still carries TCP.
                            None => datagrams = None,
                        }
                        continue;
                    }
                    message = ws_rx.next() => message,
                };
                match message {
                    Some(Ok(Message::Binary(data))) => match wire::decode_bridge_frame(&data) {
                        Some((wire::BRIDGE_TCP, payload)) => {
                            if let Err(error) = tcp_write.write_all(payload).await {
                                tracing::warn!(
                                    host_id,
                                    mode,
                                    %error,
                                    "remote desktop bridge: loopback TCP write failed"
                                );
                                return PumpEnd::HostStream;
                            }
                        }
                        Some((_, payload)) => deliver_datagram(udp, &viewer_udp, payload).await,
                        None => {
                            tracing::warn!(
                                host_id,
                                mode,
                                len = data.len(),
                                channel = data.first().copied(),
                                "remote desktop bridge: undecodable host stream frame"
                            );
                            return PumpEnd::HostStream;
                        }
                    },
                    Some(Ok(Message::Close(frame))) => {
                        tracing::warn!(
                            host_id,
                            mode,
                            ?frame,
                            "remote desktop bridge: host stream closed"
                        );
                        return PumpEnd::HostStream;
                    }
                    Some(Err(error)) => {
                        tracing::warn!(
                            host_id,
                            mode,
                            %error,
                            "remote desktop bridge: host stream failed"
                        );
                        return PumpEnd::HostStream;
                    }
                    None => {
                        tracing::warn!(
                            host_id,
                            mode,
                            "remote desktop bridge: host stream ended without a close"
                        );
                        return PumpEnd::HostStream;
                    }
                    Some(Ok(_)) => {}
                }
            }
        };
        // Per packet: only a datagram the direct path did not take uses the WebSocket.
        let collect = collect_datagrams(udp, &viewer_udp, &waiting, |payload| arm.send(payload));
        // Not `biased`: whichever direction is polled first may use up the task's turn.
        let end = tokio::select! {
            _ = stopped(stop) => PumpEnd::Stop,
            end = to_host => end,
            end = to_viewer => end,
            never = collect => match never {},
        };
        *udp_peer = viewer_udp.into_inner();
        if !matches!(end, PumpEnd::HostStream) {
            // A link that takes no more bytes takes no close frame either.
            let _ = tokio::time::timeout(CLOSE_FRAME_WAIT, ws_tx.send(Message::Close(None))).await;
        }
        matches!(end, PumpEnd::Stop)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::paired_host::direct::datagram::{
            decode_datagram_frame, spawn_datagram_reader, DatagramMux, DATAGRAM_CHANNEL_CAPACITY,
        };
        use crate::paired_host::direct::{create_quic_endpoint, generate_ephemeral_cert};
        use crate::paired_host::direct_route::DirectGuard;
        use crate::paired_host::secure_http::PairedStream;
        use crate::remote::remote_desktop::PAIR_ROUTE;
        use crate::remote::DevicePermission;
        use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

        fn http_error(code: &str, status: u16) -> ClientError {
            let mut details = serde_json::Map::new();
            details.insert("httpStatus".into(), serde_json::json!(status));
            ClientError {
                code: code.to_owned(),
                machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                    code: code.to_owned(),
                    message: String::new(),
                    retryable: false,
                    request_id: String::new(),
                    details,
                })),
                request_id: None,
                ambiguous: false,
            }
        }

        fn code_of(error: &IpcError) -> String {
            error.code.to_string()
        }

        /// A loopback WebSocket pair on the shared `PairedSocket` type: the pump takes the
        /// client end, the test plays the host bridge on the server end. Both handshakes run
        /// concurrently, the way a real upgrade does.
        async fn ws_pair() -> (PairedSocket, WebSocketStream<PairedStream>) {
            use tokio_tungstenite::tungstenite::client::IntoClientRequest;
            let (local, gateway) = tokio::io::duplex(256 * 1024);
            let request = "ws://localhost/api/v1/remote-desktop/stream"
                .into_client_request()
                .expect("ws request");
            let (client, server) = tokio::join!(
                tokio_tungstenite::client_async_with_config(
                    request,
                    MaybeTlsStream::Plain(PairedStream::Tunnel(local)),
                    None,
                ),
                tokio_tungstenite::accept_async(PairedStream::Tunnel(gateway)),
            );
            (
                client.expect("client end of the stream socket").0,
                server.expect("host end of the stream socket"),
            )
        }

        struct QuicPair {
            server_endpoint: quinn::Endpoint,
            client_endpoint: quinn::Endpoint,
            /// Played by the host.
            host: quinn::Connection,
            /// The connection the direct route publishes to the client.
            client: quinn::Connection,
        }

        impl Drop for QuicPair {
            fn drop(&mut self) {
                self.server_endpoint.close(0u32.into(), b"done");
                self.client_endpoint.close(0u32.into(), b"done");
            }
        }

        async fn quic_pair() -> QuicPair {
            let server_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("server udp");
            let client_sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("client udp");
            let server_addr = server_sock.local_addr().expect("server addr");
            let server_cert = generate_ephemeral_cert().expect("server cert");
            let client_cert = generate_ephemeral_cert().expect("client cert");
            let server_endpoint =
                create_quic_endpoint(server_sock, &server_cert, &client_cert.cert_der, true)
                    .expect("server endpoint");
            let client_endpoint =
                create_quic_endpoint(client_sock, &client_cert, &server_cert.cert_der, false)
                    .expect("client endpoint");
            let connect = async {
                client_endpoint
                    .connect(server_addr, "ferryx-direct")
                    .map_err(|e| e.to_string())?
                    .await
                    .map_err(|e| e.to_string())
            };
            let accept = async {
                let incoming = server_endpoint
                    .accept()
                    .await
                    .ok_or_else(|| "server endpoint closed".to_string())?;
                incoming.await.map_err(|e| e.to_string())
            };
            let (client, host) = tokio::try_join!(connect, accept).expect("quic handshake");
            QuicPair {
                server_endpoint,
                client_endpoint,
                host,
                client,
            }
        }

        /// Publishes the direct route the `pump` resolves, and keeps everything it owns alive.
        fn publish_direct(
            host_id: &str,
            quic: &QuicPair,
            mux: &Arc<DatagramMux>,
        ) -> (u64, tokio::task::JoinHandle<()>) {
            let reader = spawn_datagram_reader(quic.client.clone(), Arc::clone(mux));
            let mut guard = DirectGuard::new(quic.client.clone(), quic.client_endpoint.clone())
                .with_datagram_mux(Arc::clone(mux));
            guard.track(reader.abort_handle());
            let epoch = GLOBAL_DIRECT_ROUTES
                .begin_attempt(host_id, std::time::Instant::now())
                .expect("direct attempt");
            assert!(
                GLOBAL_DIRECT_ROUTES.publish(host_id, epoch, "http://127.0.0.1:1".into(), guard),
                "route published"
            );
            (epoch, reader)
        }

        fn unique_host_id(name: &str) -> String {
            format!("rd-pump-{name}-{}", uuid::Uuid::new_v4())
        }

        fn transport_mode(telemetry: &Arc<Mutex<RdTelemetry>>) -> String {
            let mut telemetry = telemetry.lock();
            telemetry
                .snapshot(None, std::time::Instant::now())
                .transport_mode
        }

        /// `(viewer tcp, pump tcp, loopback udp, viewer udp, stop tx, stop rx)` for one pump.
        type Parts = (
            TcpStream,
            TcpStream,
            Arc<UdpSocket>,
            UdpSocket,
            watch::Sender<bool>,
            watch::Receiver<bool>,
        );

        async fn parts() -> Parts {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("loopback tcp");
            let addr = listener.local_addr().expect("loopback addr");
            let viewer = TcpStream::connect(addr).await.expect("viewer tcp");
            let (pump_tcp, _) = listener.accept().await.expect("pump tcp");
            let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("loopback udp"));
            let viewer_udp = UdpSocket::bind("127.0.0.1:0").await.expect("viewer udp");
            let (stop_tx, stop_rx) = watch::channel(false);
            (viewer, pump_tcp, udp, viewer_udp, stop_tx, stop_rx)
        }

        const BOUND: std::time::Duration = std::time::Duration::from_secs(20);
        const MTU_PAYLOAD: usize = 1120;

        /// Loopback direct QUIC: 1120-byte UDP media rides datagrams both ways, no
        /// `CHANNEL_UDP` WebSocket frame is produced, and the channel is deregistered when
        /// `pump` returns.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn pump_moves_udp_over_quic_datagrams_and_cleans_up_on_exit() {
            tokio::time::timeout(BOUND, async {
                let host_id = unique_host_id("datagram");
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                let (epoch, reader) = publish_direct(&host_id, &quic, &mux);
                let channel_id = 0x77_u64;
                let telemetry = Arc::new(Mutex::new(RdTelemetry::new("rd-pump", 60)));
                let (socket, mut host_ws) = ws_pair().await;
                let (mut viewer, pump_tcp, udp, viewer_udp, stop_tx, stop_rx) = parts().await;
                let pump = tokio::spawn({
                    let udp = Arc::clone(&udp);
                    let telemetry = Arc::clone(&telemetry);
                    let host_id = host_id.clone();
                    async move {
                        let mut udp_peer = None;
                        let mut stop = stop_rx;
                        pump(
                            pump_tcp,
                            RdStreamConnection {
                                socket,
                                transport: RdBridgeTransport::Direct {
                                    epoch,
                                    dgram_channel_id: Some(channel_id),
                                },
                            },
                            &udp,
                            &mut udp_peer,
                            &mut stop,
                            &host_id,
                            Some(&telemetry),
                        )
                        .await
                    }
                });

                // Client -> host: the first datagram arriving proves registration preceded
                // the loop, so everything after this is deterministic.
                let payload = vec![0xA5_u8; MTU_PAYLOAD];
                viewer_udp
                    .send_to(&payload, udp.local_addr().expect("udp addr"))
                    .await
                    .expect("viewer send");
                let frame = quic.host.read_datagram().await.expect("host datagram");
                let (id, got) = decode_datagram_frame(frame).expect("valid datagram frame");
                assert_eq!(id, channel_id);
                assert_eq!(&got[..], &payload[..]);
                assert_eq!(transport_mode(&telemetry), TRANSPORT_QUIC_DATAGRAM);

                // Host -> client: the same size rides back on the datagram arm.
                let reply = vec![0x5A_u8; MTU_PAYLOAD];
                assert_eq!(
                    send_datagram_checked(&quic.host, channel_id, &reply),
                    DatagramSendOutcome::Sent
                );
                let mut buf = vec![0_u8; 64 * 1024];
                let (n, from) = viewer_udp.recv_from(&mut buf).await.expect("viewer udp");
                assert_eq!(&buf[..n], &reply[..]);
                assert_eq!(from.port(), udp.local_addr().expect("udp addr").port());

                // Zero `CHANNEL_UDP` WebSocket frames: the next frame the host sees is this
                // ordered TCP marker.
                viewer.write_all(b"marker").await.expect("viewer tcp write");
                let message = host_ws.next().await.expect("open").expect("frame");
                assert_eq!(
                    wire::decode_bridge_frame(&message.into_data()),
                    Some((wire::BRIDGE_TCP, &b"marker"[..]))
                );

                assert_eq!(mux.len(), 1, "registered for the life of this pump");
                stop_tx.send_replace(true);
                assert!(pump.await.expect("pump joins"), "stop ends the pump");
                assert!(mux.is_empty(), "the guard deregisters the channel on exit");
                GLOBAL_DIRECT_ROUTES.reset(&host_id);
                reader.abort();
            })
            .await
            .expect("test bounded");
        }

        /// Incoming frames the host still has ready while the viewer's own traffic waits.
        const INCOMING_FRAMES: usize = 50_000;
        /// Incoming frames sent before the viewer speaks: more than every buffer in between holds,
        /// so the pump already has a backlog.
        const INCOMING_BACKLOG: usize = 2_000;
        const INCOMING_PAYLOAD: usize = 1000;

        /// Runs the pump and the host that feeds it on one thread, looking at the sockets every
        /// turn. Which direction is served is then up to the pump, not to the machine's speed.
        fn run_on_one_thread(test: impl std::future::Future<Output = ()>) {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .event_interval(1)
                .build()
                .expect("test runtime")
                .block_on(async { tokio::time::timeout(BOUND, test).await })
                .expect("the pump did not serve the viewer in time");
        }

        /// The incoming side of a test: how much the host has sent, and when that is a backlog.
        #[derive(Default)]
        struct Incoming {
            sent: std::sync::atomic::AtomicUsize,
            backlog: tokio::sync::Notify,
        }

        impl Incoming {
            fn count(&self) {
                let sent = self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if sent == INCOMING_BACKLOG {
                    self.backlog.notify_one();
                }
            }

            fn assert_unfinished(&self) {
                let sent = self.sent.load(std::sync::atomic::Ordering::SeqCst);
                assert!(
                    sent < INCOMING_FRAMES,
                    "the viewer's traffic waited until all {sent} incoming frames were through"
                );
            }
        }

        fn spawn_pump(
            tcp: TcpStream,
            connection: RdStreamConnection,
            udp: &Arc<UdpSocket>,
            mut stop: watch::Receiver<bool>,
            host_id: &str,
        ) -> tokio::task::JoinHandle<bool> {
            let udp = Arc::clone(udp);
            let host_id = host_id.to_owned();
            tokio::spawn(async move {
                let mut udp_peer = None;
                pump(
                    tcp,
                    connection,
                    &udp,
                    &mut udp_peer,
                    &mut stop,
                    &host_id,
                    None,
                )
                .await
            })
        }

        /// Runs the SSH pump; returns what the host writes to and reads from.
        fn spawn_ssh_pump(
            tcp: TcpStream,
            udp: &Arc<UdpSocket>,
            mut stop: watch::Receiver<bool>,
        ) -> (
            tokio::io::DuplexStream,
            tokio::io::DuplexStream,
            tokio::task::JoinHandle<bool>,
        ) {
            let udp = Arc::clone(udp);
            let (host_out, input) = tokio::io::duplex(256 * 1024);
            let (output, host_in) = tokio::io::duplex(256 * 1024);
            let pump = tokio::spawn(async move {
                let mut udp_peer = None;
                pump_ssh_stdio(tcp, &udp, &mut udp_peer, input, output, &mut stop).await
            });
            (host_out, host_in, pump)
        }

        /// The next frames on both channels carry the viewer's `mic` datagram and `ping` bytes.
        async fn expect_mic_and_ping(host_ws: &mut (impl StreamExt<Item = WsItem> + Unpin)) {
            let mut seen = [false; 2];
            while seen != [true; 2] {
                let data = host_ws
                    .next()
                    .await
                    .expect("open")
                    .expect("frame")
                    .into_data();
                match wire::decode_bridge_frame(&data).expect("bridge frame") {
                    (wire::BRIDGE_UDP, payload) => {
                        assert_eq!(payload, b"mic");
                        seen[0] = true;
                    }
                    (_, payload) => {
                        assert_eq!(payload, b"ping");
                        seen[1] = true;
                    }
                }
            }
        }

        type WsItem = Result<Message, tokio_tungstenite::tungstenite::Error>;

        /// Microphone datagrams and the keepalive and input bytes of the control channel leave
        /// while the relay stream always has another video frame ready.
        #[test]
        fn viewer_traffic_leaves_while_relayed_video_never_pauses() {
            run_on_one_thread(async {
                let (socket, host_ws) = ws_pair().await;
                let (mut viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let connection = RdStreamConnection {
                    socket,
                    transport: RdBridgeTransport::Relay,
                };
                let _pump = spawn_pump(pump_tcp, connection, &udp, stop_rx, "rd-saturated");
                let pump_udp = udp.local_addr().expect("udp addr");
                let (mut host_tx, mut host_rx) = host_ws.split();
                viewer_udp.send_to(b"hello", pump_udp).await.expect("hello");
                host_rx.next().await.expect("open").expect("hello frame");

                let incoming = Arc::new(Incoming::default());
                let _host = tokio::spawn({
                    let incoming = Arc::clone(&incoming);
                    async move {
                        let frame: Bytes =
                            wire::encode_bridge_frame(wire::BRIDGE_UDP, &[0_u8; INCOMING_PAYLOAD])
                                .into();
                        for _ in 0..INCOMING_FRAMES {
                            host_tx
                                .feed(Message::Binary(frame.clone()))
                                .await
                                .expect("host video");
                            incoming.count();
                        }
                        host_tx.flush().await.expect("host flush");
                        host_tx
                    }
                });
                incoming.backlog.notified().await;
                viewer_udp.send_to(b"mic", pump_udp).await.expect("mic");
                viewer.write_all(b"ping").await.expect("ping");
                expect_mic_and_ping(&mut host_rx).await;
                incoming.assert_unfinished();
            });
        }

        /// The same with the video on the direct QUIC datagram path.
        #[test]
        fn viewer_traffic_leaves_while_direct_video_never_pauses() {
            run_on_one_thread(async {
                let host_id = unique_host_id("saturated");
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                let (epoch, reader) = publish_direct(&host_id, &quic, &mux);
                let channel_id = 0x79_u64;
                let (socket, mut host_ws) = ws_pair().await;
                let (mut viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let connection = RdStreamConnection {
                    socket,
                    transport: RdBridgeTransport::Direct {
                        epoch,
                        dgram_channel_id: Some(channel_id),
                    },
                };
                let _pump = spawn_pump(pump_tcp, connection, &udp, stop_rx, &host_id);
                let pump_udp = udp.local_addr().expect("udp addr");
                viewer_udp.send_to(b"hello", pump_udp).await.expect("hello");
                quic.host.read_datagram().await.expect("hello datagram");

                let incoming = Arc::new(Incoming::default());
                let _host = tokio::spawn({
                    let (incoming, mux) = (Arc::clone(&incoming), Arc::clone(&mux));
                    async move {
                        for sent in 0..INCOMING_FRAMES {
                            mux.dispatch(channel_id, Bytes::from_static(&[0_u8; INCOMING_PAYLOAD]));
                            incoming.count();
                            // Refills the whole channel each turn, so it is never empty when the
                            // pump looks.
                            if sent % DATAGRAM_CHANNEL_CAPACITY == 0 {
                                tokio::task::yield_now().await;
                            }
                        }
                    }
                });
                incoming.backlog.notified().await;
                viewer_udp.send_to(b"mic", pump_udp).await.expect("mic");
                viewer.write_all(b"ping").await.expect("ping");
                let mic = quic.host.read_datagram().await.expect("mic datagram");
                let (_, mic) = decode_datagram_frame(mic).expect("datagram frame");
                assert_eq!(&mic[..], b"mic");
                let ping = host_ws.next().await.expect("open").expect("frame");
                assert_eq!(
                    wire::decode_bridge_frame(&ping.into_data()),
                    Some((wire::BRIDGE_TCP, &b"ping"[..]))
                );
                incoming.assert_unfinished();
                GLOBAL_DIRECT_ROUTES.reset(&host_id);
                reader.abort();
            });
        }

        /// The same over an SSH stdio bridge.
        #[test]
        fn viewer_traffic_leaves_while_ssh_video_never_pauses() {
            use crate::remote::remote_desktop::{
                read_stdio_frame, write_stdio_frame, StreamChannel,
            };
            run_on_one_thread(async {
                let (mut viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let pump_udp = udp.local_addr().expect("udp addr");
                let (mut ssh_out, mut ssh_in, _pump) = spawn_ssh_pump(pump_tcp, &udp, stop_rx);
                viewer_udp.send_to(b"hello", pump_udp).await.expect("hello");
                read_stdio_frame(&mut ssh_in).await.expect("hello frame");

                let incoming = Arc::new(Incoming::default());
                let _host = tokio::spawn({
                    let incoming = Arc::clone(&incoming);
                    async move {
                        for _ in 0..INCOMING_FRAMES {
                            write_stdio_frame(
                                &mut ssh_out,
                                StreamChannel::Udp,
                                &[0_u8; INCOMING_PAYLOAD],
                            )
                            .await
                            .expect("host video");
                            incoming.count();
                        }
                        ssh_out
                    }
                });
                incoming.backlog.notified().await;
                viewer_udp.send_to(b"mic", pump_udp).await.expect("mic");
                viewer.write_all(b"ping").await.expect("ping");
                let mut seen = Vec::new();
                while seen.len() < 2 {
                    seen.extend(read_stdio_frame(&mut ssh_in).await.expect("viewer frame"));
                }
                seen.sort_by_key(|(channel, _)| *channel == StreamChannel::Tcp);
                assert_eq!(
                    seen,
                    [
                        (StreamChannel::Udp, b"mic".to_vec()),
                        (StreamChannel::Tcp, b"ping".to_vec())
                    ]
                );
                incoming.assert_unfinished();
            });
        }

        /// The host's last control bytes, more than the pump moves in one turn.
        const LAST_WORDS: usize = 2_000;

        async fn expect_last_words(mut viewer: TcpStream) {
            let mut received = Vec::new();
            viewer.read_to_end(&mut received).await.expect("viewer tcp");
            assert_eq!(received.len(), LAST_WORDS * 5 + 5);
            assert!(received.ends_with(b"ended"));
        }

        /// The host said why it ends the session and went away; the viewer still had something to
        /// send, which fails, and hears the reason all the same.
        #[test]
        fn the_last_words_of_the_host_outlive_a_failed_send() {
            run_on_one_thread(async {
                let (socket, mut host_ws) = ws_pair().await;
                let (mut viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let control = |bytes: &[u8]| {
                    Message::Binary(wire::encode_bridge_frame(wire::BRIDGE_TCP, bytes).into())
                };
                for _ in 0..LAST_WORDS {
                    host_ws.feed(control(b"video")).await.expect("host control");
                }
                host_ws.send(control(b"ended")).await.expect("host control");
                drop(host_ws);
                viewer.write_all(b"ping").await.expect("ping");
                let pump_udp = udp.local_addr().expect("udp addr");
                viewer_udp.send_to(b"mic", pump_udp).await.expect("mic");
                let connection = RdStreamConnection {
                    socket,
                    transport: RdBridgeTransport::Relay,
                };
                let _pump = spawn_pump(pump_tcp, connection, &udp, stop_rx, "rd-last-words");
                expect_last_words(viewer).await;
            });
        }

        /// The same over an SSH stdio bridge.
        #[test]
        fn the_last_words_of_the_host_outlive_a_failed_ssh_send() {
            use crate::remote::remote_desktop::{write_stdio_frame, StreamChannel};
            run_on_one_thread(async {
                let (mut viewer, pump_tcp, udp, _viewer_udp, _stop_tx, mut stop) = parts().await;
                viewer.write_all(b"ping").await.expect("ping");
                let (mut host_out, input) = tokio::io::duplex(256 * 1024);
                let (output, host_in) = tokio::io::duplex(256 * 1024);
                for _ in 0..LAST_WORDS {
                    write_stdio_frame(&mut host_out, StreamChannel::Tcp, b"video")
                        .await
                        .expect("host control");
                }
                write_stdio_frame(&mut host_out, StreamChannel::Tcp, b"ended")
                    .await
                    .expect("host control");
                drop((host_out, host_in));
                let mut udp_peer = None;
                tokio::join!(
                    pump_ssh_stdio(pump_tcp, &udp, &mut udp_peer, input, output, &mut stop),
                    expect_last_words(viewer),
                );
            });
        }

        /// Sends one microphone datagram after another, each only once the last one is out, until
        /// the host has long stopped getting control bytes in: the viewer reads none of them.
        async fn mic_until_the_host_is_stuck<F>(
            sent: &std::sync::atomic::AtomicUsize,
            mic: &UdpSocket,
            pump_udp: SocketAddr,
            mut host_receives: impl FnMut() -> F,
        ) where
            F: std::future::Future<Output = Vec<u8>>,
        {
            let (mut last, mut unchanged, mut seq) = (0, 0, 0_u32);
            while last == 0 || unchanged < 200 {
                seq += 1;
                mic.send_to(&seq.to_be_bytes(), pump_udp)
                    .await
                    .expect("mic");
                assert_eq!(host_receives().await, seq.to_be_bytes());
                let now = sent.load(std::sync::atomic::Ordering::SeqCst);
                unchanged = if now == last { unchanged + 1 } else { 0 };
                last = now;
            }
        }

        /// The microphone keeps going out while the viewer is too busy to read its control
        /// channel, so a blocked write in one direction does not stop the other.
        #[test]
        fn mic_leaves_while_the_viewer_reads_no_control_bytes() {
            run_on_one_thread(async {
                let (socket, host_ws) = ws_pair().await;
                let (_viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let connection = RdStreamConnection {
                    socket,
                    transport: RdBridgeTransport::Relay,
                };
                let _pump = spawn_pump(pump_tcp, connection, &udp, stop_rx, "rd-unread");
                let (mut host_tx, host_rx) = host_ws.split();
                let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let _host = tokio::spawn({
                    let sent = Arc::clone(&sent);
                    async move {
                        let frame: Bytes =
                            wire::encode_bridge_frame(wire::BRIDGE_TCP, &[0; 16 * 1024]).into();
                        while host_tx.send(Message::Binary(frame.clone())).await.is_ok() {
                            sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                });
                let host_rx = tokio::sync::Mutex::new(host_rx);
                let pump_udp = udp.local_addr().expect("udp addr");
                mic_until_the_host_is_stuck(&sent, &viewer_udp, pump_udp, || async {
                    let frame = host_rx.lock().await.next().await;
                    let data = frame.expect("open").expect("frame").into_data();
                    data[1..].to_vec()
                })
                .await;
            });
        }

        /// The same over an SSH stdio bridge.
        #[test]
        fn mic_leaves_over_ssh_while_the_viewer_reads_no_control_bytes() {
            use crate::remote::remote_desktop::{
                read_stdio_frame, write_stdio_frame, StreamChannel,
            };
            run_on_one_thread(async {
                let (_viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let (mut ssh_out, ssh_in, _pump) = spawn_ssh_pump(pump_tcp, &udp, stop_rx);
                let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let _host = tokio::spawn({
                    let sent = Arc::clone(&sent);
                    async move {
                        let chunk = [0_u8; 16 * 1024];
                        while write_stdio_frame(&mut ssh_out, StreamChannel::Tcp, &chunk)
                            .await
                            .is_ok()
                        {
                            sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                });
                let ssh_in = tokio::sync::Mutex::new(ssh_in);
                let pump_udp = udp.local_addr().expect("udp addr");
                mic_until_the_host_is_stuck(&sent, &viewer_udp, pump_udp, || async {
                    let frame = read_stdio_frame(&mut *ssh_in.lock().await).await;
                    frame.expect("frame").expect("open").1
                })
                .await;
            });
        }

        /// What waited too long is dropped, and so is the oldest of more than fit, so a link that
        /// recovers gets recent audio only.
        #[tokio::test(start_paused = true)]
        async fn waiting_datagrams_are_bounded_in_age_and_number() {
            let waiting = FreshDatagrams::default();
            waiting.push(Bytes::from_static(b"old"));
            tokio::time::advance(DATAGRAM_MAX_WAIT).await;
            waiting.push(Bytes::from_static(b"new"));
            assert_eq!(waiting.next().await, &b"new"[..]);
            for number in 0..=WAITING_DATAGRAMS {
                waiting.push(Bytes::copy_from_slice(&number.to_be_bytes()));
            }
            for number in 1..=WAITING_DATAGRAMS {
                assert_eq!(waiting.next().await, number.to_be_bytes()[..]);
            }
            let nothing_left = tokio::time::timeout(DATAGRAM_MAX_WAIT, waiting.next()).await;
            assert!(nothing_left.is_err());
        }

        /// Each `pump` invocation owns its registration: channel 1 is deregistered when the
        /// first pump ends, and the next pump streams cleanly on a fresh channel 2.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn reconnect_deregisters_the_old_channel_and_streams_on_a_fresh_one() {
            tokio::time::timeout(BOUND, async {
                let host_id = unique_host_id("reconnect");
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                let (epoch, reader) = publish_direct(&host_id, &quic, &mux);
                let telemetry = Arc::new(Mutex::new(RdTelemetry::new("rd-pump", 60)));

                // First pump on channel 1.
                let (socket, host_ws) = ws_pair().await;
                let (viewer, pump_tcp, udp, viewer_udp, _stop_tx, stop_rx) = parts().await;
                let first_pump = tokio::spawn({
                    let udp = Arc::clone(&udp);
                    let telemetry = Arc::clone(&telemetry);
                    let host_id = host_id.clone();
                    async move {
                        let mut udp_peer = None;
                        let mut stop = stop_rx;
                        pump(
                            pump_tcp,
                            RdStreamConnection {
                                socket,
                                transport: RdBridgeTransport::Direct {
                                    epoch,
                                    dgram_channel_id: Some(1),
                                },
                            },
                            &udp,
                            &mut udp_peer,
                            &mut stop,
                            &host_id,
                            Some(&telemetry),
                        )
                        .await
                    }
                });
                viewer_udp
                    .send_to(&[1_u8; MTU_PAYLOAD], udp.local_addr().expect("udp addr"))
                    .await
                    .expect("viewer send");
                let (id, _) =
                    decode_datagram_frame(quic.host.read_datagram().await.expect("host datagram"))
                        .expect("valid frame");
                assert_eq!(id, 1);
                assert_eq!(mux.len(), 1);

                // The viewer goes away, so the first pump ends on its own (not via `stop`)
                // and the host end of the stream was never closed underneath it.
                drop(viewer);
                assert!(!first_pump.await.expect("first pump joins"));
                drop(host_ws);
                assert!(mux.is_empty(), "channel 1 deregistered on pump exit");

                // Second pump on channel 2 streams cleanly over the same route.
                let (socket, mut host_ws) = ws_pair().await;
                let (mut viewer, pump_tcp, udp, viewer_udp, stop_tx, stop_rx) = parts().await;
                let second_pump = tokio::spawn({
                    let udp = Arc::clone(&udp);
                    let telemetry = Arc::clone(&telemetry);
                    let host_id = host_id.clone();
                    async move {
                        let mut udp_peer = None;
                        let mut stop = stop_rx;
                        pump(
                            pump_tcp,
                            RdStreamConnection {
                                socket,
                                transport: RdBridgeTransport::Direct {
                                    epoch,
                                    dgram_channel_id: Some(2),
                                },
                            },
                            &udp,
                            &mut udp_peer,
                            &mut stop,
                            &host_id,
                            Some(&telemetry),
                        )
                        .await
                    }
                });
                viewer_udp
                    .send_to(&[2_u8; MTU_PAYLOAD], udp.local_addr().expect("udp addr"))
                    .await
                    .expect("viewer send");
                let (id, got) =
                    decode_datagram_frame(quic.host.read_datagram().await.expect("host datagram"))
                        .expect("valid frame");
                assert_eq!(id, 2, "the reconnected stream uses its own channel");
                assert_eq!(&got[..], &[2_u8; MTU_PAYLOAD][..]);
                let reply = [0x42_u8; MTU_PAYLOAD];
                assert_eq!(
                    send_datagram_checked(&quic.host, 2, &reply),
                    DatagramSendOutcome::Sent
                );
                let mut buf = vec![0_u8; 64 * 1024];
                let (n, _) = viewer_udp.recv_from(&mut buf).await.expect("viewer udp");
                assert_eq!(&buf[..n], &reply[..]);
                assert_eq!(transport_mode(&telemetry), TRANSPORT_QUIC_DATAGRAM);

                // `CHANNEL_TCP` still rides the WebSocket on the reconnected stream.
                viewer.write_all(b"done").await.expect("viewer write");
                let message = host_ws.next().await.expect("open").expect("frame");
                assert_eq!(
                    wire::decode_bridge_frame(&message.into_data()),
                    Some((wire::BRIDGE_TCP, &b"done"[..]))
                );
                assert_eq!(mux.len(), 1);
                stop_tx.send_replace(true);
                assert!(second_pump.await.expect("second pump joins"));
                assert!(mux.is_empty());
                GLOBAL_DIRECT_ROUTES.reset(&host_id);
                reader.abort();
            })
            .await
            .expect("test bounded");
        }

        /// Without a datagram channel the pump reports the WebSocket transport and carries
        /// loopback UDP as `CHANNEL_UDP` frames: `ws_direct` for a direct stream the host did
        /// not accept datagrams on, `ws_relay` for a relayed one.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn no_datagram_channel_pumps_udp_over_the_websocket() {
            tokio::time::timeout(BOUND, async {
                for (transport, expected) in [
                    (
                        RdBridgeTransport::Direct {
                            epoch: 1,
                            dgram_channel_id: None,
                        },
                        TRANSPORT_WS_DIRECT,
                    ),
                    (RdBridgeTransport::Relay, TRANSPORT_WS_RELAY),
                ] {
                    let host_id = unique_host_id("ws");
                    let telemetry = Arc::new(Mutex::new(RdTelemetry::new("rd-pump", 60)));
                    let (socket, mut host_ws) = ws_pair().await;
                    let (mut viewer, pump_tcp, udp, viewer_udp, stop_tx, stop_rx) = parts().await;
                    let pump = tokio::spawn({
                        let udp = Arc::clone(&udp);
                        let telemetry = Arc::clone(&telemetry);
                        let host_id = host_id.clone();
                        async move {
                            let mut udp_peer = None;
                            let mut stop = stop_rx;
                            pump(
                                pump_tcp,
                                RdStreamConnection { socket, transport },
                                &udp,
                                &mut udp_peer,
                                &mut stop,
                                &host_id,
                                Some(&telemetry),
                            )
                            .await
                        }
                    });

                    let payload = vec![0x11_u8; MTU_PAYLOAD];
                    viewer_udp
                        .send_to(&payload, udp.local_addr().expect("udp addr"))
                        .await
                        .expect("viewer send");
                    let message = host_ws.next().await.expect("open").expect("frame");
                    let data = message.into_data();
                    let (channel, got) = wire::decode_bridge_frame(&data).expect("bridge frame");
                    assert_eq!(channel, wire::BRIDGE_UDP, "UDP rides the WebSocket");
                    assert_eq!(got, &payload[..]);
                    assert_eq!(transport_mode(&telemetry), expected);

                    // Host -> client over the same WS channel reaches the viewer's UDP socket.
                    let frame = wire::encode_bridge_frame(wire::BRIDGE_UDP, b"pong");
                    host_ws
                        .send(Message::Binary(frame.into()))
                        .await
                        .expect("host send");
                    let mut buf = vec![0_u8; 2048];
                    let (n, _) = viewer_udp.recv_from(&mut buf).await.expect("viewer udp");
                    assert_eq!(&buf[..n], b"pong");

                    // `CHANNEL_TCP` stays on the WebSocket in the fallback path too.
                    viewer.write_all(b"tcp").await.expect("viewer write");
                    let message = host_ws.next().await.expect("open").expect("frame");
                    assert_eq!(
                        wire::decode_bridge_frame(&message.into_data()),
                        Some((wire::BRIDGE_TCP, &b"tcp"[..]))
                    );

                    drop(viewer);
                    assert!(!pump.await.expect("pump joins"));
                    drop(stop_tx);
                }
            })
            .await
            .expect("test bounded");
        }

        #[test]
        fn transport_errors_map_to_contract_codes() {
            assert_eq!(
                code_of(&map_client_error(&ClientError::local("HOST_UNAVAILABLE"))),
                RD_HOST_OFFLINE
            );
            assert_eq!(
                code_of(&map_client_error(&http_error("HOST_UNAVAILABLE", 409))),
                RD_HOST_OFFLINE
            );
            assert_eq!(
                code_of(&map_client_error(&http_error(
                    "PAIRED_HOST_REMOTE_ERROR",
                    409
                ))),
                RD_HOST_DISABLED
            );
            assert_eq!(
                code_of(&map_client_error(&http_error("NOT_FOUND", 404))),
                RD_UNSUPPORTED
            );
            assert_eq!(
                code_of(&map_client_error(&ClientError::local(
                    "MACHINE_ACCESS_REQUIRED"
                ))),
                RD_PERMISSION_REQUIRED
            );
            let other = map_client_error(&ClientError::local("PAYLOAD_TOO_LARGE"));
            assert_eq!(code_of(&other), RD_CONNECT_FAILED);
            assert_eq!(other.details.unwrap()["cause"], "PAYLOAD_TOO_LARGE");
            // Its own code: the UI words errors by code alone.
            assert_eq!(
                code_of(&map_client_error(&ClientError::local(
                    "RD_HOST_UNAVAILABLE"
                ))),
                RD_HOST_START_FAILED
            );
        }

        #[test]
        fn pairing_grant_becomes_an_owner_record() {
            let key = base64::engine::general_purpose::STANDARD.encode([7_u8; 32]);
            let body = serde_json::json!({ "pairingId": "p1", "keyB64": key, "hostName": "Desk" });
            let record = pairing_record(body.to_string().as_bytes(), 42).unwrap();
            assert_eq!((record.id.as_str(), record.name.as_str()), ("p1", "Desk"));
            assert_eq!(record.key, vec![7_u8; 32]);
            assert_eq!(record.added_at_unix_ms, 42);
            assert_eq!(record.trust, ferryx_rd_proto::PairingTrust::Owner);
            let short = base64::engine::general_purpose::STANDARD.encode([7_u8; 16]);
            let body =
                serde_json::json!({ "pairingId": "p1", "keyB64": short, "hostName": "Desk" });
            assert!(pairing_record(body.to_string().as_bytes(), 0).is_err());
            assert!(pairing_record(b"not json", 0).is_err());
        }

        /// C3 regression: with remote desktop hosting OFF on the far machine the pane must get a
        /// typed refusal instead of waiting. The gateway answers the pair route with 409 +
        /// RD_HOST_DISABLED before any socket upgrade, and the viewer's transport maps that 409
        /// to the same RD_HOST_DISABLED code the pane renders as "turned off". This drives the
        /// real gateway router and the real MachineClient, so a regression in either the route or
        /// the mapping fails here rather than showing up as a spinner in the GUI.
        #[test]
        fn a_disabled_host_refuses_the_pair_route_before_any_stream() {
            let dir = tempfile::tempdir().expect("tempdir");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("runtime");
            let state = {
                let _context = rt.enter();
                Arc::new(crate::remote::state::RemoteGatewayState::new_with_paths(
                    Arc::new(crate::terminal::TerminalService::default()),
                    crate::worktree::WorkspaceRegistry::new(),
                    Some(dir.path().join("remote-config.json")),
                    Some(dir.path().join("remote-auth.json")),
                ))
            };
            // Explicitly turn remote desktop off so we verify the opt-out refusal path.
            state
                .remote_desktop
                .set(false, true, true, false)
                .expect("disable host");
            assert!(!state.remote_desktop.state().enabled);

            let listener = rt
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
                .expect("bind gateway");
            let gateway = listener.local_addr().expect("gateway addr");
            let router = crate::remote::create_remote_router(Arc::clone(&state));
            let server = rt.spawn(async move { axum::serve(listener, router).await });

            let code = state
                .auth_manager
                .issue_test_grant(
                    DevicePermission::Control,
                    crate::remote::auth::DeviceAccessScope::Machine,
                )
                .expect("machine pairing code");
            let (token, _device) = state
                .auth_manager
                .exchange_pairing_code(&code, "c3 disabled host")
                .expect("exchange pairing code");

            let started = std::time::Instant::now();
            let (status, body) = rt.block_on(async {
                let http = reqwest::Client::builder()
                    .no_proxy()
                    .build()
                    .expect("http client");
                let response = http
                    .post(format!("http://{gateway}{PAIR_ROUTE}"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .expect("pair request");
                (
                    response.status().as_u16(),
                    response.bytes().await.expect("pair body").to_vec(),
                )
            });
            let elapsed = started.elapsed();
            assert_eq!(
                status,
                409,
                "disabled host must answer 409: {}",
                String::from_utf8_lossy(&body)
            );
            let refusal: serde_json::Value = serde_json::from_slice(&body).expect("refusal JSON");
            assert_eq!(
                refusal["code"], "RD_HOST_DISABLED",
                "typed refusal: {refusal}"
            );
            // Well inside the pane's 30 s budget: the refusal is immediate, not a timeout.
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "refusal took {elapsed:?}, expected an immediate answer"
            );

            // The same refusal travels through the client's error mapping to the pane's code.
            let mut details = serde_json::Map::new();
            details.insert("httpStatus".into(), serde_json::json!(status));
            let client_error = ClientError {
                code: refusal["code"].as_str().unwrap_or_default().to_owned(),
                machine_error: Some(Box::new(crate::remote::machine_protocol::MachineError {
                    code: refusal["code"].as_str().unwrap_or_default().to_owned(),
                    message: refusal["message"].as_str().unwrap_or_default().to_owned(),
                    retryable: false,
                    request_id: String::new(),
                    details,
                })),
                request_id: None,
                ambiguous: false,
            };
            assert_eq!(code_of(&map_client_error(&client_error)), RD_HOST_DISABLED);

            server.abort();
        }

        #[test]
        fn ssh_bridge_header_parses_pair_grant_and_typed_errors() {
            let key_b64 = base64::engine::general_purpose::STANDARD.encode([0x42_u8; 32]);
            let ok_line = serde_json::json!({
                "pairingId": "FERRYX-0123456789ABCDEF",
                "keyB64": key_b64,
                "hostName": "Studio Linux",
            })
            .to_string();
            let parsed = parse_ssh_bridge_header(&ok_line, 1234).expect("valid header");
            assert_eq!(parsed.id, "FERRYX-0123456789ABCDEF");
            assert_eq!(parsed.name, "Studio Linux");
            assert_eq!(parsed.key, [0x42_u8; 32]);

            let err_line = r#"{"error":{"code":"RD_HOST_DISABLED","message":"remote desktop hosting is off"}}"#;
            let err = parse_ssh_bridge_header(err_line, 1234).unwrap_err();
            assert_eq!(code_of(&err), RD_HOST_DISABLED);
        }

        #[test]
        fn ssh_rd_bridge_args_builds_posix_and_windows_commands() {
            use crate::ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};
            use crate::ssh::{SshAuthMethod, SshHost, SshHostSource};

            let host = SshHost {
                os: None,
                id: "win-1".into(),
                label: "Windows Box".into(),
                hostname: "100.80.1.9".into(),
                username: Some("sook".into()),
                port: Some(22),
                identity_file: None,
                jump_host: None,
                source: SshHostSource::Manual,
                auth_method: SshAuthMethod::Key,
                disabled: None,
                shell: None,
            };

            let posix_args = ssh_rd_bridge_args(&host, None, None);
            let posix_cmd = posix_args.last().expect("posix command");
            assert!(posix_cmd.contains("exec \"$b\" rd-bridge"));
            assert!(posix_cmd.contains("RD_HOST_OFFLINE"));
            let bundled = posix_cmd
                .find("/Applications/Ferryx.app/Contents/MacOS/ferryx-cli")
                .expect("the installed app's CLI is a candidate");
            let on_path = posix_cmd
                .find("\"$HOME/.local/bin/ferryx-cli\"")
                .expect("a user-installed CLI is still a candidate");
            assert!(
                bundled < on_path,
                "the self-updating app bundle must win over a possibly stale CLI copy"
            );

            let win_env = RemoteEnvironment {
                os: None,
                platform: RemotePlatform::Windows,
                executor: RemoteExecutor::Powershell,
                version: "5.1".into(),
                home: r"C:\Users\sook".into(),
                temp: r"C:\Users\sook\AppData\Local\Temp".into(),
                git: true,
            };
            let win_args = ssh_rd_bridge_args(&host, None, Some(&win_env));
            let win_cmd = win_args.last().expect("windows command");
            assert!(win_cmd
                .starts_with("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand "));
            let encoded = win_cmd.rsplit(' ').next().expect("base64 payload");
            let raw_utf16 = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .expect("valid base64");
            let u16s: Vec<u16> = raw_utf16
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let decoded = String::from_utf16(&u16s).expect("valid utf16");
            assert!(decoded.contains("ProcessStartInfo"));
            assert!(decoded.contains("UseShellExecute = $false"));
            assert!(decoded.contains("$psi.Arguments = 'rd-bridge'"));
            assert!(decoded.contains("ferryx-cli.exe"));
            assert!(decoded.contains("ferryx.exe"));
            assert!(decoded.contains("RD_HOST_OFFLINE"));
            let win_installed_loop = decoded
                .find("foreach ($p in $installed)")
                .expect("installed Windows app candidates are checked");
            let win_path_loop = decoded
                .find("Get-Command $name")
                .expect("PATH lookup remains a fallback");
            let win_fallback_loop = decoded
                .find("foreach ($p in $candidates)")
                .expect("standalone bin directories remain a fallback");
            assert!(
                win_installed_loop < win_path_loop && win_path_loop < win_fallback_loop,
                "installed Windows Ferryx binaries must precede PATH and standalone bin fallbacks"
            );
            assert!(
                decoded.contains("'Ferryx\\ferryx-cli.exe'")
                    && decoded.contains("'Ferryx\\bin\\ferryx-cli.exe'"),
                "both installed root CLI and legacy bin fallback must be present"
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ssh_stdio_pump_preserves_chunked_frames_under_concurrent_client_traffic() {
            use crate::remote::remote_desktop::{
                read_stdio_frame, write_stdio_frame, StreamChannel,
            };

            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind tcp");
                let tcp_addr = listener.local_addr().expect("tcp addr");
                let bridge_udp = UdpSocket::bind(("127.0.0.1", 0))
                    .await
                    .expect("bind bridge udp");
                let bridge_udp_addr = bridge_udp.local_addr().expect("bridge udp addr");
                let client_udp = UdpSocket::bind(("127.0.0.1", 0))
                    .await
                    .expect("bind client udp");

                let (mut ssh_stdout_writer, ssh_stdout_reader) = tokio::io::duplex(4096);
                let (ssh_stdin_writer, mut ssh_stdin_reader) = tokio::io::duplex(64 * 1024);
                let (stop_tx, mut stop_rx) = watch::channel(false);

                let pump_task = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.expect("accept");
                    let mut udp_peer = None;
                    pump_ssh_stdio(
                        tcp,
                        &bridge_udp,
                        &mut udp_peer,
                        ssh_stdout_reader,
                        ssh_stdin_writer,
                        &mut stop_rx,
                    )
                    .await
                });

                let mut client_tcp = TcpStream::connect(tcp_addr).await.expect("connect");
                client_udp
                    .send_to(b"hello-udp", bridge_udp_addr)
                    .await
                    .expect("client udp probe");

                // Read client TCP/UDP outbound traffic coming out of ssh stdin concurrently.
                let stdin_collector = tokio::spawn(async move {
                    let mut client_tcp_bytes = Vec::new();
                    let mut saw_udp = false;
                    while let Some((ch, payload)) = read_stdio_frame(&mut ssh_stdin_reader)
                        .await
                        .expect("stdin frame")
                    {
                        match ch {
                            StreamChannel::Tcp => client_tcp_bytes.extend_from_slice(&payload),
                            StreamChannel::Udp => {
                                if payload == b"hello-udp" {
                                    saw_udp = true;
                                }
                            }
                        }
                        if client_tcp_bytes.len() >= 24 * 32 && saw_udp {
                            break;
                        }
                    }
                    (client_tcp_bytes, saw_udp, ssh_stdin_reader)
                });

                let expected_host_len = 24 * 64;
                let client_tcp_task = tokio::spawn(async move {
                    let (mut r, mut w) = client_tcp.split();
                    let writer = async {
                        for idx in 0_u8..24 {
                            w.write_all(&[0xC0 + idx; 32])
                                .await
                                .expect("client tcp write");
                            tokio::task::yield_now().await;
                        }
                    };
                    let mut received = Vec::new();
                    let mut buf = [0_u8; 256];
                    let reader = async {
                        while received.len() < expected_host_len {
                            let n = r.read(&mut buf).await.expect("client tcp read");
                            assert!(
                                n > 0,
                                "unexpected client EOF after {} bytes",
                                received.len()
                            );
                            received.extend_from_slice(&buf[..n]);
                        }
                    };
                    tokio::join!(writer, reader);
                    (received, client_tcp)
                });

                // Drip host frames 1 byte at a time across yields while client TCP/UDP traffic
                // wakes tokio::select! mid-frame.
                let mut expected_host_tcp = Vec::new();
                for idx in 0_u8..24 {
                    let payload = vec![idx; 64];
                    expected_host_tcp.extend_from_slice(&payload);
                    let mut encoded = Vec::new();
                    write_stdio_frame(&mut encoded, StreamChannel::Tcp, &payload)
                        .await
                        .expect("encode host tcp");
                    for chunk in encoded.chunks(1) {
                        ssh_stdout_writer
                            .write_all(chunk)
                            .await
                            .expect("drip host tcp");
                        tokio::task::yield_now().await;
                    }
                }
                write_stdio_frame(&mut ssh_stdout_writer, StreamChannel::Udp, b"frame-1")
                    .await
                    .expect("host udp frame");

                let mut ubuf = [0_u8; 64];
                let (un, _) = client_udp
                    .recv_from(&mut ubuf)
                    .await
                    .expect("client udp recv");
                assert_eq!(&ubuf[..un], b"frame-1");

                // Hold client_tcp open until stop_tx fires so pump_ssh_stdio exits via stop,
                // not via client TCP EOF.
                let (received_host_tcp, _keep_client_tcp_open) =
                    client_tcp_task.await.expect("client tcp join");
                assert_eq!(received_host_tcp, expected_host_tcp);
                let (client_tcp_bytes, saw_udp, _keep_stdin_open) =
                    stdin_collector.await.expect("stdin join");
                assert_eq!(client_tcp_bytes.len(), 24 * 32);
                assert!(saw_udp);

                let _ = stop_tx.send(true);
                assert!(pump_task.await.expect("pump join"));
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ssh_stdio_bridge_reopens_on_reconnect() {
            use crate::remote::remote_desktop::{
                read_stdio_frame, write_stdio_frame, StreamChannel,
            };
            use std::sync::atomic::{AtomicUsize, Ordering};

            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind tcp");
                let tcp_addr = listener.local_addr().expect("tcp addr");
                let bridge_udp = UdpSocket::bind(("127.0.0.1", 0)).await.expect("bind udp");
                let (stop_tx, stop_rx) = watch::channel(false);

                let (mut first_out_tx, first_out_rx) = tokio::io::duplex(1024);
                let (first_in_tx, mut first_in_rx) = tokio::io::duplex(1024);

                let (mut second_out_tx, second_out_rx) = tokio::io::duplex(1024);
                let (second_in_tx, mut second_in_rx) = tokio::io::duplex(1024);
                let second_pair = Arc::new(Mutex::new(Some((second_out_rx, second_in_tx))));
                let cleaned = Arc::new(AtomicUsize::new(0));
                let cleaned_clone = Arc::clone(&cleaned);

                let bridge_task = tokio::spawn(run_ssh_stdio_bridge_with(
                    listener,
                    bridge_udp,
                    (first_out_rx, first_in_tx, 1_usize),
                    move || {
                        let pair = second_pair.lock().take();
                        async move {
                            pair.map(|(r, w)| (r, w, 2_usize))
                                .ok_or_else(|| rd_error(RD_HOST_OFFLINE, "no second stream"))
                        }
                    },
                    move |_| {
                        let cleaned = Arc::clone(&cleaned_clone);
                        async move {
                            cleaned.fetch_add(1, Ordering::SeqCst);
                        }
                    },
                    stop_rx,
                    None,
                ));

                // First connection works, then SSH stream drops cleanly.
                let mut c1 = TcpStream::connect(tcp_addr).await.expect("c1 connect");
                c1.write_all(b"one").await.expect("c1 write");
                assert_eq!(
                    read_stdio_frame(&mut first_in_rx).await.expect("first in"),
                    Some((StreamChannel::Tcp, b"one".to_vec()))
                );
                write_stdio_frame(&mut first_out_tx, StreamChannel::Tcp, b"ack1")
                    .await
                    .expect("first out");
                let mut ack1 = [0_u8; 4];
                c1.read_exact(&mut ack1).await.expect("c1 read");
                assert_eq!(&ack1, b"ack1");
                drop(first_out_tx);
                drop(first_in_rx);
                drop(c1);

                // Viewer reconnects over the same loopback listener and triggers reopen().
                let mut c2 = TcpStream::connect(tcp_addr).await.expect("c2 connect");
                c2.write_all(b"two").await.expect("c2 write");
                assert_eq!(
                    read_stdio_frame(&mut second_in_rx)
                        .await
                        .expect("second in"),
                    Some((StreamChannel::Tcp, b"two".to_vec()))
                );
                write_stdio_frame(&mut second_out_tx, StreamChannel::Tcp, b"ack2")
                    .await
                    .expect("second out");
                let mut ack2 = [0_u8; 4];
                c2.read_exact(&mut ack2).await.expect("c2 read");
                assert_eq!(&ack2, b"ack2");

                let _ = stop_tx.send(true);
                bridge_task.await.expect("bridge join");
                assert_eq!(cleaned.load(Ordering::SeqCst), 2);
            })
            .await
            .expect("test bounded");
        }
    }
}

/// Live end-to-end session: real host, gateway routes and client bridge (ignored; needs a
/// capturable display).
#[cfg(all(test, feature = "remote-desktop"))]
#[path = "remote_desktop_live_tests.rs"]
mod live_tests;

#[cfg(test)]
#[path = "remote_desktop_contract_tests.rs"]
mod contract_tests;

#[cfg(feature = "remote-desktop")]
#[path = "remote_desktop_probe.rs"]
pub mod probe;
