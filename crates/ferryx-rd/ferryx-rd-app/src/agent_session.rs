//! Reusable headless RD agent session (`ManagedRdAgentSession`).
//!
//! Connects a [`ClientSession`] to a host (either loopback `RemoteDesktopHost` inside the Ferryx
//! daemon or a standalone host), continuously decodes video frames on a worker thread, maintains
//! live multi-monitor/resolution/policy/clipboard/cursor state, and implements
//! [`AgentServerBackend`].

use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex, RwLock,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ferryx_rd_decode::HevcDecoder;
use ferryx_rd_proto::{
    ClipboardSyncDirection, ClipboardSyncOrigin, ClipboardSyncRequest, ControlMessage,
    StreamCodecPreference, StreamOptionsRequest,
};
use tracing::{debug, warn};

use crate::{
    agent_error::AgentFailure,
    agent_input::{
        CursorOverlay, CursorSnapshot, ExtendedScreenInfo, FrameMetadata, MonitorInfo, ScreenInfo,
    },
    agent_server::{AgentServerBackend, FrameSnapshot, PartialSendError},
    frame_queue::{FrameQueue, FrameQueueConfig, PlayoutMode},
    ClientSession, CursorState, PairingRecord, SessionConfig, SessionEvent,
};

const DEFAULT_FPS: u16 = 30;
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(10);
const CLIPBOARD_REQUEST_WAIT: Duration = Duration::from_millis(350);
const DISPLAY_SWITCH_WAIT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
struct LiveMeta {
    screen: ScreenInfo,
    active_display: u8,
    host_os: Option<String>,
    allow_input: bool,
    allow_clipboard: bool,
    cursor: Option<CursorState>,
    last_clipboard: Option<(u64, String)>,
    stream_options_seq: u64,
}

pub struct ManagedRdAgentSession {
    backend: Arc<ManagedBackend>,
    running: Arc<AtomicBool>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

struct ManagedBackend {
    session: ClientSession,
    pairing: PairingRecord,
    meta: RwLock<LiveMeta>,
    latest_snapshot: Mutex<Option<(u32, u32, Arc<Vec<u8>>, FrameMetadata, Instant)>>,
    frame_changed: Arc<tokio::sync::Notify>,
    clipboard_cond: (Mutex<u64>, std::sync::Condvar),
    display_cond: (Mutex<u64>, std::sync::Condvar),
    request_id: AtomicU32,
    alive: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
}

impl ManagedRdAgentSession {
    /// Connects to a host (typically loopback `127.0.0.1` for Ferryx daemon-owned RD agent
    /// sessions) using a minted [`PairingRecord`] and waits up to [`FIRST_FRAME_WAIT`] for the
    /// initial video frame so screenshots are immediately ready.
    pub fn connect_with_pairing(
        host: impl Into<String>,
        tcp_port: u16,
        udp_port: u16,
        client_name: impl Into<String>,
        pairing: PairingRecord,
    ) -> Result<Self, String> {
        let host = host.into();
        let config = SessionConfig {
            host: host.clone(),
            tcp_port,
            udp_port,
            client_name: client_name.into(),
            capabilities: SessionConfig::implemented_capabilities(),
            pairing_store_path: None,
            connect_timeout: Duration::from_secs(10),
            handshake_ack_timeout: Duration::from_secs(10),
        };
        let session = ClientSession::new(config).map_err(|e| e.to_string())?;
        let ready = session
            .connect_with_pairing(pairing.clone())
            .map_err(|e| e.to_string())?;
        let tcp_runtime = session.spawn_tcp_runtime().map_err(|e| e.to_string())?;
        session
            .set_udp_read_timeout(Some(Duration::from_millis(10)))
            .map_err(|e| e.to_string())?;
        let _ = session.send_control(ControlMessage::RequestKeyFrame);

        let scale = ready.server.scale.max(0.1);
        let logical_w = ready.server.width as u32;
        let logical_h = ready.server.height as u32;
        let phys_w = (logical_w as f32 * scale).round().max(1.0) as u32;
        let phys_h = (logical_h as f32 * scale).round().max(1.0) as u32;
        let host_os = session.host_os().map(str::to_owned);

        let running = Arc::new(AtomicBool::new(true));
        let alive = Arc::new(AtomicBool::new(true));
        let frame_changed = Arc::new(tokio::sync::Notify::new());

        let backend = Arc::new(ManagedBackend {
            session: session.clone(),
            pairing,
            meta: RwLock::new(LiveMeta {
                screen: ScreenInfo {
                    width: phys_w,
                    height: phys_h,
                    scale: ready.server.scale,
                    logical_width: Some(logical_w),
                    logical_height: Some(logical_h),
                    monitors: vec![MonitorInfo {
                        id: 0,
                        name: "Primary Display".to_string(),
                        x: 0,
                        y: 0,
                        width: phys_w,
                        height: phys_h,
                        scale: ready.server.scale,
                        is_primary: true,
                    }],
                    connected_host: host,
                },
                active_display: 0,
                host_os,
                allow_input: true,
                allow_clipboard: true,
                cursor: None,
                last_clipboard: None,
                stream_options_seq: 0,
            }),
            latest_snapshot: Mutex::new(None),
            frame_changed: Arc::clone(&frame_changed),
            clipboard_cond: (Mutex::new(0), std::sync::Condvar::new()),
            display_cond: (Mutex::new(0), std::sync::Condvar::new()),
            request_id: AtomicU32::new(1),
            alive: Arc::clone(&alive),
            running: Arc::clone(&running),
        });

        let frame_rx = Arc::new(FrameQueue::with_config(
            FrameQueueConfig::for_fps(u32::from(DEFAULT_FPS), PlayoutMode::Immediate),
            session.receiver_trace(),
        ));
        let frame_tx = Arc::clone(&frame_rx);

        // UDP receiver thread
        let udp_backend = Arc::clone(&backend);
        let udp_handle = std::thread::Builder::new()
            .name("ferryx-rd-agent-udp".into())
            .spawn(move || {
                while udp_backend.running.load(Ordering::Relaxed)
                    && udp_backend.alive.load(Ordering::Relaxed)
                {
                    match udp_backend.session.receive_udp_event() {
                        Ok(SessionEvent::Frame(assembled)) => {
                            let now = Instant::now();
                            match frame_tx.push((assembled, now)) {
                                Ok(true) => {
                                    let _ = udp_backend
                                        .session
                                        .send_control(ControlMessage::RequestKeyFrame);
                                }
                                Ok(false) => {}
                                Err(_) => break,
                            }
                        }
                        Ok(SessionEvent::Cursor(cursor)) => {
                            if let Ok(mut meta) = udp_backend.meta.write() {
                                meta.cursor = Some(cursor);
                            }
                        }
                        Ok(_) => {}
                        Err(err) if crate::is_rejected_datagram(&err) => {
                            debug!(%err, "dropped rejected UDP datagram");
                        }
                        Err(err) => {
                            if let crate::SessionError::Io(ref io_err) = err {
                                if matches!(
                                    io_err.kind(),
                                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                                ) {
                                    std::thread::yield_now();
                                    continue;
                                }
                            }
                            if udp_backend.running.load(Ordering::Relaxed) {
                                warn!(%err, "rd agent UDP receiver ended");
                            }
                            break;
                        }
                    }
                }
                let _ = frame_tx.stop();
            })
            .map_err(|e| format!("failed to spawn RD agent UDP receiver: {e}"))?;

        // TCP + decode loop thread
        let decode_backend = Arc::clone(&backend);
        let first_frame_ready = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let first_frame_signal = Arc::clone(&first_frame_ready);
        let decode_handle = std::thread::Builder::new()
            .name("ferryx-rd-agent-decode".into())
            .spawn(move || {
                let mut decoder: Option<HevcDecoder> = None;
                let mut current_codec: Option<ferryx_rd_decode::CodecKind> = None;
                let mut last_size: Option<(u32, u32)> = None;
                let frame_counter = AtomicU64::new(0);
                let mut tcp_runtime = tcp_runtime;

                while decode_backend.running.load(Ordering::Relaxed)
                    && decode_backend.alive.load(Ordering::Relaxed)
                {
                    while let Ok(event_res) = tcp_runtime.events().try_recv() {
                        match event_res {
                            Ok(SessionEvent::Clipboard(text)) => {
                                let seq = {
                                    let mut guard = decode_backend.clipboard_cond.0.lock().unwrap();
                                    *guard = guard.wrapping_add(1);
                                    *guard
                                };
                                if let Ok(mut meta) = decode_backend.meta.write() {
                                    meta.last_clipboard = Some((seq, text));
                                }
                                decode_backend.clipboard_cond.1.notify_all();
                            }
                            Ok(SessionEvent::Cursor(cursor)) => {
                                if let Ok(mut meta) = decode_backend.meta.write() {
                                    meta.cursor = Some(cursor);
                                }
                            }
                            Ok(SessionEvent::StreamConfig(msg)) => match msg {
                                ControlMessage::HostDisplayList(list) => {
                                    if let Ok(mut meta) = decode_backend.meta.write() {
                                        let scale = meta.screen.scale;
                                        meta.screen.monitors = list
                                            .displays
                                            .iter()
                                            .map(|d| MonitorInfo {
                                                id: u32::from(d.index),
                                                name: d.name.clone(),
                                                x: 0,
                                                y: 0,
                                                width: d.width,
                                                height: d.height,
                                                scale,
                                                is_primary: d.primary,
                                            })
                                            .collect();
                                        let active_dims = meta
                                            .screen
                                            .monitors
                                            .iter()
                                            .find(|m| m.id == u32::from(meta.active_display))
                                            .map(|m| (m.width, m.height));
                                        if let Some((w, h)) = active_dims {
                                            if w > 0 && h > 0 {
                                                meta.screen.width = w;
                                                meta.screen.height = h;
                                            }
                                        }
                                    }
                                }
                                ControlMessage::StreamOptionsActive(active) => {
                                    let _ = frame_rx.reconfigure(FrameQueueConfig::for_fps(
                                        u32::from(active.fps.max(1)),
                                        PlayoutMode::Immediate,
                                    ));
                                    if let Ok(mut meta) = decode_backend.meta.write() {
                                        meta.active_display = active.display_index;
                                        if active.width > 0 && active.height > 0 {
                                            meta.screen.width = active.width;
                                            meta.screen.height = active.height;
                                            let s = meta.screen.scale.max(0.1);
                                            meta.screen.logical_width =
                                                Some((active.width as f32 / s).round() as u32);
                                            meta.screen.logical_height =
                                                Some((active.height as f32 / s).round() as u32);
                                        }
                                        meta.stream_options_seq =
                                            meta.stream_options_seq.wrapping_add(1);
                                    }
                                    {
                                        let mut seq = decode_backend.display_cond.0.lock().unwrap();
                                        *seq = seq.wrapping_add(1);
                                        decode_backend.display_cond.1.notify_all();
                                    }
                                    let size_changed =
                                        last_size != Some((active.width, active.height));
                                    if size_changed {
                                        decoder = None;
                                        current_codec = None;
                                        let _ = decode_backend
                                            .session
                                            .send_control(ControlMessage::RequestKeyFrame);
                                    }
                                }
                                ControlMessage::HostPolicy(policy) => {
                                    if let Ok(mut meta) = decode_backend.meta.write() {
                                        meta.allow_input = policy.allow_input;
                                        meta.allow_clipboard = policy.allow_clipboard;
                                    }
                                }
                                ControlMessage::GuestPermissions(p) => {
                                    if let Ok(mut meta) = decode_backend.meta.write() {
                                        meta.allow_input = p.keyboard && p.mouse;
                                        meta.allow_clipboard = p.clipboard;
                                    }
                                }
                                ControlMessage::SessionEnded(_) => {
                                    decode_backend.alive.store(false, Ordering::SeqCst);
                                    decode_backend.frame_changed.notify_waiters();
                                    break;
                                }
                                _ => {}
                            },
                            Ok(_) => {}
                            Err(err) => {
                                warn!(%err, "rd agent TCP runtime ended");
                                decode_backend.alive.store(false, Ordering::SeqCst);
                                decode_backend.frame_changed.notify_waiters();
                                break;
                            }
                        }
                    }

                    if !decode_backend.alive.load(Ordering::Relaxed) {
                        break;
                    }

                    match frame_rx.recv_timeout(Duration::from_millis(15)) {
                        Ok((assembled, _ts)) => {
                            let is_key = assembled.header.is_key_frame;
                            let data = &assembled.data;
                            if decoder.is_none() {
                                if let Ok((kind, dec)) = HevcDecoder::from_keyframe_auto(data) {
                                    let _ = decode_backend
                                        .session
                                        .set_decoder_backend(format!("{:?}", dec.acceleration()));
                                    current_codec = Some(kind);
                                    decoder = Some(dec);
                                } else {
                                    continue;
                                }
                            } else if is_key {
                                if let Ok(new_kind) = ferryx_rd_decode::detect_codec(data) {
                                    if current_codec.is_some_and(|c| c != new_kind) {
                                        if let Ok((k, dec)) = HevcDecoder::from_keyframe_auto(data)
                                        {
                                            current_codec = Some(k);
                                            decoder = Some(dec);
                                        }
                                    }
                                }
                            }
                            let Some(dec) = decoder.as_mut() else {
                                continue;
                            };
                            match dec.decode(data, assembled.timestamp_ms as i64) {
                                Ok(frames) => {
                                    if let Some(last) = frames.into_iter().last() {
                                        let w = last.width;
                                        let h = last.height;
                                        last_size = Some((w, h));
                                        let y_len = (w as usize) * (h as usize);
                                        let uv_len = (w as usize) * (h as usize).div_ceil(2);
                                        let mut buf = last.y_plane;
                                        buf.resize(y_len, 0);
                                        buf.reserve_exact(uv_len);
                                        if last.uv_plane.len() >= uv_len {
                                            buf.extend_from_slice(&last.uv_plane[..uv_len]);
                                        } else {
                                            buf.extend_from_slice(&last.uv_plane);
                                            buf.resize(y_len + uv_len, 128);
                                        }
                                        let frame_id =
                                            frame_counter.fetch_add(1, Ordering::SeqCst) + 1;
                                        let meta = FrameMetadata {
                                            frame_id,
                                            timestamp_ms: last.timestamp_ms as u64,
                                            age_ms: 0,
                                        };
                                        let now = Instant::now();
                                        if let Ok(mut slot) = decode_backend.latest_snapshot.lock()
                                        {
                                            *slot = Some((w, h, Arc::new(buf), meta, now));
                                        }
                                        if let Ok(mut live) = decode_backend.meta.write() {
                                            if live.screen.width != w || live.screen.height != h {
                                                live.screen.width = w;
                                                live.screen.height = h;
                                                let s = live.screen.scale.max(0.1);
                                                live.screen.logical_width =
                                                    Some((w as f32 / s).round() as u32);
                                                live.screen.logical_height =
                                                    Some((h as f32 / s).round() as u32);
                                            }
                                        }
                                        decode_backend.frame_changed.notify_waiters();
                                        let (lock, cvar) = &*first_frame_signal;
                                        let mut ready_flag = lock.lock().unwrap();
                                        if !*ready_flag {
                                            *ready_flag = true;
                                            cvar.notify_all();
                                        }
                                    }
                                }
                                Err(err) => {
                                    debug!(%err, "rd agent decode error; requesting keyframe");
                                    let _ = decode_backend
                                        .session
                                        .send_control(ControlMessage::RequestKeyFrame);
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }

                decode_backend.alive.store(false, Ordering::SeqCst);
                decode_backend.frame_changed.notify_waiters();
                let (lock, cvar) = &*first_frame_signal;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
                let _ = decode_backend
                    .session
                    .send_control(ControlMessage::Disconnect);
                let _ = tcp_runtime.stop();
                let _ = decode_backend.session.disconnect();
            })
            .map_err(|e| format!("failed to spawn RD agent decode worker: {e}"))?;

        // Wait briefly for the first decoded frame so immediate screenshot calls succeed.
        let (lock, cvar) = &*first_frame_ready;
        let guard = lock.lock().unwrap();
        let _ = cvar.wait_timeout_while(guard, FIRST_FRAME_WAIT, |ready| !*ready);

        Ok(Self {
            backend,
            running,
            workers: Mutex::new(vec![udp_handle, decode_handle]),
        })
    }

    pub fn backend(&self) -> Arc<dyn AgentServerBackend> {
        self.backend.clone()
    }

    pub fn is_alive(&self) -> bool {
        self.backend.is_session_alive()
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.backend.alive.store(false, Ordering::SeqCst);
        self.backend.frame_changed.notify_waiters();
        let _ = self.backend.session.disconnect();
        if let Ok(mut workers) = self.workers.lock() {
            for handle in workers.drain(..) {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for ManagedRdAgentSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl ManagedBackend {
    fn send_failure(&self, error: &crate::SessionError) -> String {
        if crate::should_reconnect(error) {
            // Mark the warm session dead so the supervisor layer re-pairs a fresh
            // TCP + UDP/decode session (required for Windows worker port rotation).
            self.alive.store(false, Ordering::SeqCst);
            self.frame_changed.notify_waiters();
        }
        crate::backend_error_message(error)
    }
}

impl AgentServerBackend for ManagedBackend {
    fn send_input_event(&self, event: ferryx_rd_proto::InputEvent) -> Result<(), String> {
        let is_reset = event.event_type == ferryx_rd_proto::InputEventType::Reset;
        if !self.is_session_alive() && !is_reset {
            return Err("RD_SESSION_DISCONNECTED: remote desktop session ended".into());
        }
        self.session
            .send_input(event)
            .map_err(|error| self.send_failure(&error))
    }

    fn send_input_events(
        &self,
        events: &[ferryx_rd_proto::InputEvent],
    ) -> Result<(), PartialSendError> {
        if events.is_empty() {
            return Ok(());
        }
        let all_reset = events
            .iter()
            .all(|e| e.event_type == ferryx_rd_proto::InputEventType::Reset);
        if !self.is_session_alive() && !all_reset {
            return Err(AgentFailure::session_closed().message.into());
        }
        let mut applied = 0;
        self.session
            .send_inputs_counted(events, &mut applied)
            .map_err(|error| PartialSendError {
                applied,
                message: self.send_failure(&error),
            })
    }

    fn send_unicode_text(&self, text: &str, pos: (f32, f32)) -> Result<usize, PartialSendError> {
        if !self.is_session_alive() {
            return Err(AgentFailure::session_closed().message.into());
        }
        let mut applied = 0;
        match self
            .session
            .send_unicode_text_counted(text, pos.0, pos.1, &mut applied)
        {
            Ok(()) => Ok(applied),
            Err(error) => Err(PartialSendError {
                applied,
                message: self.send_failure(&error),
            }),
        }
    }

    fn get_screen_info(&self) -> ScreenInfo {
        self.meta
            .read()
            .map(|m| m.screen.clone())
            .unwrap_or_else(|_| ScreenInfo {
                width: 0,
                height: 0,
                scale: 1.0,
                logical_width: None,
                logical_height: None,
                monitors: Vec::new(),
                connected_host: String::new(),
            })
    }

    fn get_extended_screen_info(&self) -> ExtendedScreenInfo {
        let Ok(meta) = self.meta.read() else {
            return ExtendedScreenInfo::from(self.get_screen_info());
        };
        let cursor = meta.cursor.map(|c| CursorSnapshot {
            x: c.x,
            y: c.y,
            visible: c.x >= 0.0 && c.y >= 0.0,
            cursor_type: c.cursor_type,
            shape_id: c.shape_id,
        });
        ExtendedScreenInfo {
            screen: meta.screen.clone(),
            active_display: meta.active_display,
            host_os: meta.host_os.clone(),
            allow_input: meta.allow_input
                && !self.session.other_viewer_in_control().unwrap_or(false),
            allow_clipboard: meta.allow_clipboard,
            cursor,
        }
    }

    fn get_cursor_overlay(&self) -> Option<CursorOverlay> {
        let cursor = self.meta.read().ok()?.cursor?;
        if cursor.x < 0.0 || cursor.y < 0.0 {
            return None;
        }
        let shape = if cursor.shape_id != 0 {
            self.session.cursor_shape(cursor.shape_id).ok().flatten()
        } else {
            None
        };
        Some(CursorOverlay {
            cursor: CursorSnapshot {
                x: cursor.x,
                y: cursor.y,
                visible: true,
                cursor_type: cursor.cursor_type,
                shape_id: cursor.shape_id,
            },
            shape,
        })
    }

    fn get_latest_frame_nv12(&self) -> Option<(u32, u32, Arc<Vec<u8>>)> {
        let lock = self.latest_snapshot.lock().ok()?;
        let (w, h, buf, _, _) = lock.as_ref()?;
        Some((*w, *h, Arc::clone(buf)))
    }

    fn get_latest_frame_metadata(&self) -> Option<FrameMetadata> {
        let lock = self.latest_snapshot.lock().ok()?;
        let (_, _, _, mut meta, received_at) = lock.as_ref()?.clone();
        meta.age_ms = received_at.elapsed().as_millis() as u64;
        Some(meta)
    }

    fn get_latest_frame_snapshot(&self) -> Option<FrameSnapshot> {
        let lock = self.latest_snapshot.lock().ok()?;
        let (width, height, buffer, mut meta, received_at) = lock.as_ref()?.clone();
        meta.age_ms = received_at.elapsed().as_millis() as u64;
        Some(FrameSnapshot {
            width,
            height,
            buffer,
            metadata: Some(meta),
        })
    }

    fn frame_changed_notify(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.frame_changed))
    }

    fn read_clipboard(&self) -> Result<String, String> {
        if !self.is_session_alive() {
            return Err("RD_SESSION_DISCONNECTED: remote desktop session ended".into());
        }
        if !self.meta.read().map(|m| m.allow_clipboard).unwrap_or(true) {
            return Err("RD_CLIPBOARD_DISABLED: host clipboard sharing is disabled".into());
        }
        let before = *self.clipboard_cond.0.lock().unwrap();
        let req_id = self.request_id.fetch_add(1, Ordering::SeqCst);
        let _ = self
            .session
            .send_control(ControlMessage::ClipboardSyncRequest(ClipboardSyncRequest {
                request_id: req_id,
                direction: ClipboardSyncDirection::HostToClient,
                origin: ClipboardSyncOrigin::LocalPasteboard,
            }));
        let guard = self.clipboard_cond.0.lock().unwrap();
        let _ = self
            .clipboard_cond
            .1
            .wait_timeout_while(guard, CLIPBOARD_REQUEST_WAIT, |seq| *seq == before);
        let text = self
            .meta
            .read()
            .ok()
            .and_then(|m| m.last_clipboard.as_ref().map(|(_, t)| t.clone()))
            .unwrap_or_default();
        Ok(text)
    }

    fn write_clipboard(&self, text: &str) -> Result<(), String> {
        if !self.is_session_alive() {
            return Err("RD_SESSION_DISCONNECTED: remote desktop session ended".into());
        }
        if !self.meta.read().map(|m| m.allow_clipboard).unwrap_or(true) {
            return Err("RD_CLIPBOARD_DISABLED: host clipboard sharing is disabled".into());
        }
        self.session
            .send_clipboard_text(text.to_owned())
            .map_err(|e| crate::backend_error_message(&e))?;
        let seq = {
            let mut guard = self.clipboard_cond.0.lock().unwrap();
            *guard = guard.wrapping_add(1);
            *guard
        };
        if let Ok(mut meta) = self.meta.write() {
            meta.last_clipboard = Some((seq, text.to_owned()));
        }
        Ok(())
    }

    fn switch_display(&self, display_index: u8) -> Result<ExtendedScreenInfo, String> {
        if !self.is_session_alive() {
            return Err("RD_SESSION_DISCONNECTED: remote desktop session ended".into());
        }
        let before = *self.display_cond.0.lock().unwrap();
        let req_id = self.request_id.fetch_add(1, Ordering::SeqCst);
        self.session
            .request_stream_options(StreamOptionsRequest {
                request_id: req_id,
                scale_permille: 1000,
                fps: DEFAULT_FPS,
                codec: StreamCodecPreference::Auto,
                display_index,
                bitrate: 0,
            })
            .map_err(|e| crate::backend_error_message(&e))?;
        let guard = self.display_cond.0.lock().unwrap();
        let _ = self
            .display_cond
            .1
            .wait_timeout_while(guard, DISPLAY_SWITCH_WAIT, |seq| *seq == before);
        Ok(self.get_extended_screen_info())
    }

    fn is_session_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && self.running.load(Ordering::Relaxed)
    }

    fn supports_session_disconnect(&self) -> bool {
        true
    }

    fn try_disconnect_session(&self) -> Result<(), String> {
        self.running.store(false, Ordering::SeqCst);
        self.alive.store(false, Ordering::SeqCst);
        self.frame_changed.notify_waiters();
        Ok(())
    }
}
