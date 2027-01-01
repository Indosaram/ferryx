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

use crate::display_refresh::{self, DisplayRefreshInfo};
use crate::state::{end_pages_before, RdPage, RemoteDesktopState};
use crate::surface::RdNativeSurface;
use crate::transport::{
    self, rd_error, RD_CONNECT_FAILED, RD_NOT_FOUND, RD_PERMISSION_REQUIRED, RD_UNSUPPORTED,
};
use crate::viewer::{self, RdScaleMode, ViewerRuntime};
use crate::viewer_mic;
use crate::wire::{
    self, InputMapper, RdDisplayMode, RdInputEvent, RdSessionMeta, RdSpecialKeyAction,
    RdStreamOptions,
};
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::IpcError;
use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_paired_host_runtime::client::MachineClient;
use ferryx_paired_host_runtime::inventory::{AuthStatus, GrantScope};
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_rd_app::ipc_stats::RdSessionStats;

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
    /// The joined share to open, in place of a Machine grant of this device. The host decides
    /// what the share allows.
    pub share_grant_id: Option<String>,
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

impl From<RdLogicalBounds> for ferryx_native_terminal::LogicalBounds {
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
    find_session(id).ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))
}

#[derive(Debug, Clone)]
enum RdTransferTarget {
    Paired { host_id: String, generation: Epoch },
    Ssh(ferryx_ssh::SshHost),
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
    pub byte_length: u64,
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
    page: RdPage,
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
    capture_state: Mutex<Option<RemoteDesktopState>>,
}

fn map_input_session_error(error: ferryx_rd_app::SessionError) -> IpcError {
    match error {
        ferryx_rd_app::SessionError::PermissionDenied => rd_error(
            RD_PERMISSION_REQUIRED,
            "The host does not allow input from this session",
        ),
        ferryx_rd_app::SessionError::OtherViewerInControl => rd_error(
            RD_PERMISSION_REQUIRED,
            "Another viewer controls this desktop",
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
fn register_session(state: &RemoteDesktopState, entry: &Arc<RdSession>) -> Result<(), IpcError> {
    SESSIONS
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(entry.session_id.clone(), Arc::clone(entry));
    let page = state.page(&entry.page.window_label);
    if entry.page.is_replaced_by(&page) {
        end_pages_before(&page);
        return Err(rd_error(
            RD_CONNECT_FAILED,
            "The page that opened this remote desktop session is gone",
        ));
    }
    Ok(())
}

/// Ends the sessions of the pages that `page` replaced, each on a thread of its own because
/// winding one down can wait for its link.
pub(crate) fn end_sessions_before(page: &RdPage) {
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

pub(crate) fn has_live_session(id: &str) -> bool {
    SESSIONS
        .lock()
        .as_ref()
        .is_some_and(|sessions| sessions.contains_key(id))
}

pub(crate) fn flush_local_clipboard_before_paste(session_id: &str) {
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

pub(crate) fn handle_macos_captured_key(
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
    ferryx_remote_core::auth::canonical_identity_dir()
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
    run_blocking(move || {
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
pub async fn connect<R: tauri::Runtime, F>(
    window: tauri::Window<R>,
    host_id: String,
    options: Option<RdConnectOptions>,
    frames: Channel<Response>,
    get_ssh_store_path: F,
) -> Result<RdConnectResponse, IpcError>
where
    F: FnOnce() -> Result<PathBuf, IpcError>,
{
    let options = options.unwrap_or_default();
    let rd_state = window.state::<RemoteDesktopState>().inner().clone();
    let page = rd_state.page(window.label());
    let own_page = page.clone();
    // The AppKit/GTK query may wait on the main thread; keep it off the reactor.
    let refresh_window = window.clone();
    let refresh = run_blocking(move || {
        // The page before this one may still be winding down; its microphone must be off
        // before this one opens a session.
        viewer_mic::SWITCHBOARD.close_pages_before(&own_page);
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
    ) = if let (None, Some(ssh_host_id)) = (
        &options.share_grant_id,
        host_id.strip_prefix(transport::SSH_HOST_PREFIX),
    ) {
        let aliases = service
            .ssh_aliases()
            .await
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.message))?;
        if let Some(paired) = paired_hosts.into_iter().find(|candidate| {
            ferryx_paired_host_runtime::inventory::reaches_by_ssh(candidate, &aliases, ssh_host_id)
                && candidate.grant_scope == GrantScope::Machine
                && candidate.auth_status == AuthStatus::Paired
        }) {
            let client = Arc::new(MachineClient::new());
            let body = client
                .remote_desktop_pair(&service, paired.host_id.clone(), paired.generation, None)
                .await
                .map_err(|error| transport::map_client_error(&error))?;
            let pairing = transport::pairing_record(&body, now_unix_ms())?;
            let first = client
                .remote_desktop_stream_with_transport(
                    &service,
                    paired.host_id.clone(),
                    paired.generation,
                    None,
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
                    share: None,
                },
                initial_route,
            )
        } else {
            let store_path = get_ssh_store_path()?;
            let ssh_id = ssh_host_id.to_owned();
            let ssh_host =
                run_blocking(move || ferryx_ssh::projects::enabled_host(&store_path, &ssh_id))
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
        let share = options.share_grant_id.clone();
        let machine =
            host.grant_scope == GrantScope::Machine && host.auth_status == AuthStatus::Paired;
        if !machine && share.is_none() {
            return Err(rd_error(
                RD_PERMISSION_REQUIRED,
                "Remote desktop needs a current Machine pairing with control access",
            ));
        }
        let client = Arc::new(MachineClient::new());
        let body = client
            .remote_desktop_pair(&service, host_id.clone(), host.generation, share.as_deref())
            .await
            .map_err(|error| transport::map_client_error(&error))?;
        let pairing = transport::pairing_record(&body, now_unix_ms())?;
        let first = client
            .remote_desktop_stream_with_transport(
                &service,
                host_id.clone(),
                host.generation,
                share.as_deref(),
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
                host_id,
                generation: host.generation,
                share,
            },
            initial_route,
        )
    };
    let store_path = dir.join(PAIRING_FILE);
    let record = pairing.clone();
    let path = store_path.clone();
    run_blocking(move || {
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
    let _ = ferryx_rd_net::configure_udp_buffers(&udp, ferryx_rd_net::LOOPBACK_UDP_BUFFER_BYTES);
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
        let event = viewer_mic::RdMicStateEvent {
            rd_session_id: mic_session_id.clone(),
            state,
        };
        if let Err(error) = mic_window.emit(viewer_mic::MIC_STATE_EVENT, event) {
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
            share,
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
                    share,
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

pub async fn input(rd_session_id: String, events: Vec<RdInputEvent>) -> Result<(), IpcError> {
    let entry = find_session(&rd_session_id)
        .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
    let slice = &events[..events.len().min(MAX_EVENTS_PER_CALL)];
    let mut total_unicode_units: usize = 0;
    for event in slice {
        if let RdInputEvent::UnicodeText { text } = event {
            total_unicode_units = total_unicode_units.saturating_add(text.encode_utf16().count());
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
    run_blocking(move || execute_input_ops(&entry.session, &entry.shared, &entry.runtime, ops))
        .await
}

pub async fn set_input_capture<R: tauri::Runtime>(
    window: tauri::Window<R>,
    state: &RemoteDesktopState,
    session_id: Option<String>,
    capture_shortcuts: bool,
    remap_cmd_to_ctrl: bool,
    fullscreen: Option<bool>,
) -> Result<(), IpcError> {
    let label = window.label().to_owned();
    let fullscreen = fullscreen.unwrap_or(false);
    if let Some(ref sid) = session_id {
        if let Some(entry) = find_session(sid) {
            entry.mapper.lock().set_remap_cmd_to_ctrl(remap_cmd_to_ctrl);
            *entry.capture_state.lock() = Some(state.clone());
            if (capture_shortcuts || fullscreen) && window.is_focused().unwrap_or(false) {
                state.note_window_focus(&label, true);
            }
            state.set_capture(
                label,
                Some(sid.clone()),
                capture_shortcuts,
                remap_cmd_to_ctrl,
                fullscreen,
            );
        } else {
            state.clear_session(sid);
        }
    } else {
        state.set_capture(label, None, false, remap_cmd_to_ctrl, false);
    }
    Ok(())
}

pub async fn read_local_clipboard() -> Result<String, IpcError> {
    run_blocking(|| {
        crate::media::read_local_clipboard_text()
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
    })
    .await
}

pub async fn write_local_clipboard(text: String) -> Result<(), IpcError> {
    if text.len() > ferryx_rd_proto::MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize {
        return Err(rd_error(
            RD_INVALID_OPTIONS,
            "Clipboard text exceeds the 2 MiB remote desktop limit",
        ));
    }
    run_blocking(move || {
        crate::media::write_local_clipboard_text(&text)
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
    })
    .await
}

pub async fn stats(rd_session_id: String) -> Result<RdSessionStats, IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    let receiver = entry.session.receiver_snapshot().ok();
    let stats = entry
        .shared
        .telemetry
        .lock()
        .snapshot(receiver, std::time::Instant::now());
    Ok(stats)
}

pub async fn display_refresh<R: tauri::Runtime>(
    window: tauri::Window<R>,
) -> Result<DisplayRefreshInfo, IpcError> {
    run_blocking(move || Ok(display_refresh::query_window_refresh_rate(&window))).await
}

pub async fn set_options(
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
            run_blocking(move || {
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
        run_blocking(move || {
            session
                .set_clipboard_enabled(enabled)
                .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
        })
        .await?;
    }
    // Unchanged settings produce no request; changed ones get the next request id.
    renegotiate(shared, false).await
}

pub async fn set_audio(rd_session_id: String, muted: bool, volume: f32) -> Result<(), IpcError> {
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

pub async fn list_audio_devices() -> Result<Vec<crate::media::RdAudioDeviceInfo>, IpcError> {
    run_blocking(|| {
        crate::media::list_audio_output_devices()
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
    })
    .await
}

pub async fn set_audio_device(
    rd_session_id: String,
    device_name: Option<String>,
) -> Result<(), IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    run_blocking(move || {
        crate::media::RdAudioPlayer::set_output_device(&entry.shared.audio, device_name)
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
pub async fn set_mic(rd_session_id: String, enabled: bool) -> Result<(), IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    // Waits for a capture frame in progress, so it stays off the reactor.
    run_blocking(move || {
        viewer_mic::SWITCHBOARD
            .set_enabled(&entry.shared.mic, enabled)
            .ok_or_else(mic_not_ready)
    })
    .await
}

pub async fn list_mic_devices() -> Result<Vec<crate::media::RdAudioDeviceInfo>, IpcError> {
    run_blocking(|| {
        crate::media::list_audio_input_devices()
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
    })
    .await
}

/// Selects the input device by name; `None` follows the system default. Never turns it on.
pub async fn set_mic_device(
    rd_session_id: String,
    device_name: Option<String>,
) -> Result<(), IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    run_blocking(move || {
        entry
            .shared
            .mic
            .with(|mic| mic.set_device(device_name))
            .ok_or_else(mic_not_ready)
    })
    .await
}

pub fn parse_mac_address(mac: &str) -> Result<[u8; 6], IpcError> {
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

pub fn build_wol_magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0u8; 102];
    packet[..6].fill(0xFF);
    for i in 0..16 {
        packet[6 + i * 6..6 + (i + 1) * 6].copy_from_slice(&mac);
    }
    packet
}

pub async fn wake_on_lan(
    mac_address: String,
    broadcast_addr: Option<String>,
) -> Result<(), IpcError> {
    let mac = parse_mac_address(&mac_address)?;
    let target = broadcast_addr
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "255.255.255.255:9".to_owned());
    let packet = build_wol_magic_packet(mac);
    run_blocking(move || {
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

async fn send_clipboard_text_checked(rd_session_id: String, text: String) -> Result<(), IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    let max_bytes = entry.session.max_clipboard_text_bytes();
    if text.len() > max_bytes {
        let message = viewer::clipboard_oversized_notice_message(max_bytes);
        entry.runtime.emit_notice("error", &message);
        return Err(rd_error(RD_INVALID_OPTIONS, message));
    }
    run_blocking(move || {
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

pub async fn clipboard_send(rd_session_id: String, text: String) -> Result<(), IpcError> {
    send_clipboard_text_checked(rd_session_id, text).await
}

/// The host's answer to a take control request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdTakeControlResult {
    pub granted: bool,
    /// The owner now: this viewer when granted, else whoever keeps it; empty for nobody.
    pub owner_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RdReleaseControlResult {
    /// False when this viewer did not own input.
    pub released: bool,
}

/// Makes this viewer the only one whose input the host accepts.
pub async fn take_control(rd_session_id: String) -> Result<RdTakeControlResult, IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    match request_control(entry, ClientSession::take_control).await? {
        ControlMessage::TakeControlResponse(response) => Ok(RdTakeControlResult {
            granted: response.granted,
            owner_id: response.owner_id,
        }),
        _ => Err(unexpected_control_answer()),
    }
}

/// Hands input to another viewer; the only one that may drive keeps it.
pub async fn release_control(rd_session_id: String) -> Result<RdReleaseControlResult, IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    match request_control(entry, ClientSession::release_control).await? {
        ControlMessage::ReleaseControlResponse(response) => Ok(RdReleaseControlResult {
            released: response.released,
        }),
        _ => Err(unexpected_control_answer()),
    }
}

fn unexpected_control_answer() -> IpcError {
    rd_error(
        RD_CONNECT_FAILED,
        "The remote host answered a different control request",
    )
}

/// Sends a control ownership request and waits for the host's answer.
async fn request_control(
    entry: Arc<RdSession>,
    send: fn(&ClientSession) -> Result<(), ferryx_rd_app::SessionError>,
) -> Result<ControlMessage, IpcError> {
    run_blocking(move || {
        let answer = entry.shared.begin_control().ok_or_else(|| {
            rd_error(
                RD_CONNECT_FAILED,
                "A control request is already waiting for the host",
            )
        })?;
        if let Err(error) = send(&entry.session) {
            entry.shared.clear_control();
            return Err(match error {
                ferryx_rd_app::SessionError::Unsupported => rd_error(
                    RD_UNSUPPORTED,
                    "The remote host does not support taking control",
                ),
                other => rd_error(RD_CONNECT_FAILED, other.to_string()),
            });
        }
        answer
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| {
                entry.shared.clear_control();
                rd_error(
                    RD_CONNECT_FAILED,
                    match error {
                        std::sync::mpsc::RecvTimeoutError::Timeout => {
                            "Timed out waiting for the host's answer"
                        }
                        std::sync::mpsc::RecvTimeoutError::Disconnected => {
                            "The remote desktop session ended before the host answered"
                        }
                    },
                )
            })
    })
    .await
}

pub async fn special_key(
    rd_session_id: String,
    action: RdSpecialKeyAction,
) -> Result<(), IpcError> {
    let entry = find_session(&rd_session_id)
        .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
    if action == RdSpecialKeyAction::CtrlAltDel {
        return run_blocking(move || {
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
            run_blocking(move || {
                entry_step
                    .session
                    .send_inputs(&[ev])
                    .map_err(map_input_session_error)
            })
            .await?;
        }
        return Ok(());
    }
    run_blocking(move || {
        entry
            .session
            .send_inputs(&mapped)
            .map_err(map_input_session_error)
    })
    .await
}

pub async fn set_stream_options(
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
    let meta = run_blocking(move || {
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

pub async fn send_clipboard(rd_session_id: String, text: String) -> Result<(), IpcError> {
    send_clipboard_text_checked(rd_session_id, text).await
}

pub async fn set_audio_muted(rd_session_id: String, muted: bool) -> Result<bool, IpcError> {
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
pub async fn set_display_mode(
    rd_session_id: String,
    display_index: u8,
    mode: Option<RdDisplayMode>,
) -> Result<(), IpcError> {
    static NEXT_REQUEST_ID: AtomicU32 = AtomicU32::new(1);
    let entry = session_or_not_found(&rd_session_id)?;
    run_blocking(move || {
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

pub async fn request_keyframe(rd_session_id: String) -> Result<(), IpcError> {
    let entry = find_session(&rd_session_id)
        .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
    run_blocking(move || {
        entry
            .session
            .send_control(ControlMessage::RequestKeyFrame)
            .map_err(|error| rd_error(RD_CONNECT_FAILED, error.to_string()))
    })
    .await
}

pub async fn surface_attach<R: tauri::Runtime>(
    window: tauri::Window<R>,
    rd_session_id: String,
    bounds: RdLogicalBounds,
) -> Result<RdSurfaceAttachResponse, IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    // Surface creation dispatches synchronously to the UI thread on macOS and Windows.
    let target = window;
    let created = run_blocking(move || {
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

pub async fn surface_update_bounds(
    rd_session_id: String,
    bounds: Option<RdLogicalBounds>,
    visible: bool,
) -> Result<(), IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    // The decode thread holds the slot lock through present, and configure is a
    // swapchain rebuild; neither may stall an async runtime worker.
    run_blocking(move || {
        let mut slot = entry.shared.surface_slot.lock();
        if let Some(surface) = slot.surface.as_mut() {
            surface.update_bounds(bounds.map(Into::into), visible);
        }
        Ok(())
    })
    .await
}

pub async fn surface_detach(rd_session_id: String) -> Result<(), IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
    // Releasing the native target may wait on UI-thread teardown; idempotent.
    run_blocking(move || {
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

pub async fn send_clipboard_image<F, Fut>(
    rd_session_id: String,
    png_base64: Option<String>,
    read_local_image: F,
) -> Result<usize, IpcError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Option<Vec<u8>>, IpcError>>,
{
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
        _ => match read_local_image().await? {
            Some(bytes) => bytes,
            None => {
                return Err(rd_error(
                    RD_INVALID_OPTIONS,
                    "No image found in the local clipboard",
                ))
            }
        },
    };
    let png = run_blocking(move || {
        crate::media::ensure_png_bytes(&raw_bytes).map_err(|msg| rd_error(RD_INVALID_OPTIONS, msg))
    })
    .await?;
    let byte_length = png.len();
    if byte_length > ferryx_rd_proto::MAX_CLIPBOARD_IMAGE_BYTES as usize {
        return Err(rd_error(
            RD_INVALID_OPTIONS,
            "The clipboard image exceeds the 8 MiB remote desktop limit",
        ));
    }
    run_blocking(move || {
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

pub async fn copy_clipboard_image<F, Fut>(
    png_base64: String,
    write_local_png: F,
) -> Result<(), IpcError>
where
    F: FnOnce(Vec<u8>) -> Fut,
    Fut: std::future::Future<Output = Result<(), IpcError>>,
{
    use base64::Engine as _;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(png_base64.trim())
        .map_err(|_| {
            rd_error(
                RD_INVALID_OPTIONS,
                "Clipboard image payload is not valid base64",
            )
        })?;
    let png = run_blocking(move || {
        crate::media::ensure_png_bytes(&bytes).map_err(|msg| rd_error(RD_INVALID_OPTIONS, msg))
    })
    .await?;
    write_local_png(png).await
}

pub async fn upload_file<L: DaemonLifecycle>(
    daemon: &Arc<DaemonClient<L>>,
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
    if bytes.len() > ferryx_foundation::paste_storage::MAX_REMOTE_DROP_FILE_BYTES {
        return Err(rd_error(
            RD_INVALID_OPTIONS,
            format!(
                "File exceeds the {} MiB remote desktop upload limit",
                ferryx_foundation::paste_storage::MAX_REMOTE_DROP_FILE_BYTES / (1024 * 1024)
            ),
        ));
    }
    let safe_name = sanitize_rd_file_name(&file_name);
    let byte_length = bytes.len();
    let remote_path = match &entry.target {
        RdTransferTarget::Ssh(host) => {
            ferryx_ssh::direct::upload_temp_file(host, &safe_name, bytes).await?
        }
        RdTransferTarget::Paired { host_id, .. } => {
            let host =
                ferryx_paired_host_runtime::upload::resolve_paired_host_by_id(daemon, host_id)
                    .await?;
            ferryx_paired_host_runtime::upload::upload_temp_bytes_to_host(
                daemon,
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

pub async fn download_file<R: tauri::Runtime, L: DaemonLifecycle>(
    app: &tauri::AppHandle<R>,
    daemon: &Arc<DaemonClient<L>>,
    rd_session_id: String,
    remote_path: String,
) -> Result<RdDownloadedFile, IpcError> {
    let entry = session_or_not_found(&rd_session_id)?;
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
    let cache_root = app
        .path()
        .app_cache_dir()
        .unwrap_or_else(|_| download_dir.clone());
    let (local_path, resolved_remote_path, byte_length) = match &entry.target {
        RdTransferTarget::Ssh(host) => {
            let fetched =
                ferryx_ssh::remote_file::download_ssh_file_to_dir(host, &remote_path, download_dir)
                    .await?;
            (fetched.local_path, fetched.remote_path, fetched.byte_length)
        }
        RdTransferTarget::Paired {
            host_id,
            generation,
        } => {
            let (local, resolved, len) =
                ferryx_paired_host_runtime::file_read::download_paired_file_by_host(
                    daemon,
                    host_id,
                    *generation,
                    &remote_path,
                    &cache_root,
                    &download_dir,
                )
                .await?;
            (local.to_string_lossy().into_owned(), resolved, len)
        }
    };
    Ok(RdDownloadedFile {
        local_path,
        remote_path: resolved_remote_path,
        byte_length,
    })
}

pub async fn disconnect(rd_session_id: String) -> Result<(), IpcError> {
    let entry = remove_session(&rd_session_id)
        .ok_or_else(|| rd_error(RD_NOT_FOUND, "That remote desktop session has ended"))?;
    // Joining the pipeline threads blocks; keep it off the async reactor.
    run_blocking(move || {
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
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(RD_NOT_FOUND.to_owned())
        );
    }

    const MISSING: &str = "missing-rd-session";
    const BOUND: std::time::Duration = std::time::Duration::from_secs(10);

    /// A session of `page` with a microphone its host allows, and the signal its shutdown
    /// sends. No link is opened.
    fn session_of(
        page: &RdPage,
    ) -> (
        Arc<RdSession>,
        tokio::sync::watch::Receiver<bool>,
        crate::mic::tests::FakeMic,
    ) {
        use crate::mic::tests::{granted, uplink};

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
        viewer_mic::SWITCHBOARD.state(&entry.shared.mic).is_some()
    }

    #[tokio::test]
    async fn a_new_page_ends_the_old_pages_sessions_and_a_late_cleanup_spares_its_own() {
        use viewer_mic::SWITCHBOARD;

        let state = RemoteDesktopState::default();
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
        end_pages_before(&new_page);

        for kept in [&new, &elsewhere] {
            assert!(has_live_session(&kept.session_id));
            assert!(is_microphone_there(kept));
            remove_session(&kept.session_id);
        }
        assert!(!*new_stopped.borrow());
    }

    #[tokio::test]
    async fn a_session_whose_page_went_away_while_it_connected_is_refused_and_ended() {
        let state = RemoteDesktopState::default();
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
        app.manage(RemoteDesktopState::default());
        let window = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let state = app.state::<RemoteDesktopState>();
        let page = state.page("main");
        let (other, ..) = session_of(&page);
        register_session(&state, &other).unwrap();
        let capture = |session_id: &str| {
            set_input_capture(
                window.as_ref().window(),
                state.inner(),
                Some(session_id.to_owned()),
                true,
                true,
                None,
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

    #[tokio::test]
    async fn capture_state_isolates_windows_tracks_fullscreen_and_focus_and_protects_active_owner()
    {
        use crate::state::RdCaptureMode;
        use std::sync::atomic::AtomicUsize;

        let app = tauri::test::mock_app();
        app.manage(RemoteDesktopState::default());
        let win_a = tauri::WebviewWindowBuilder::new(&app, "win-a", Default::default())
            .build()
            .unwrap();
        let win_b = tauri::WebviewWindowBuilder::new(&app, "win-b", Default::default())
            .build()
            .unwrap();
        let state = app.state::<RemoteDesktopState>();
        let observer_calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&observer_calls);
        state.set_capture_observer(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));

        let (sess_a, ..) = session_of(&state.page("win-a"));
        let (sess_a2, ..) = session_of(&state.page("win-a"));
        let (sess_b, ..) = session_of(&state.page("win-b"));
        register_session(&state, &sess_a).unwrap();
        register_session(&state, &sess_a2).unwrap();
        register_session(&state, &sess_b).unwrap();

        // Fullscreen capture on win-a and windowed capture on win-b coexist independently.
        set_input_capture(
            win_a.as_ref().window(),
            state.inner(),
            Some(sess_a.session_id.clone()),
            true,
            true,
            Some(true),
        )
        .await
        .unwrap();
        set_input_capture(
            win_b.as_ref().window(),
            state.inner(),
            Some(sess_b.session_id.clone()),
            true,
            true,
            Some(false),
        )
        .await
        .unwrap();

        assert_eq!(
            state.capture_mode_for_window("win-a"),
            RdCaptureMode::Fullscreen
        );
        assert_eq!(
            state.capture_mode_for_window("win-b"),
            RdCaptureMode::Windowed
        );
        assert!(state.is_window_capturing_fullscreen("win-a"));
        assert!(!state.is_window_capturing_fullscreen("win-b"));

        // Non-owning session disabling capture in win-a must not clobber sess_a.
        set_input_capture(
            win_a.as_ref().window(),
            state.inner(),
            Some(sess_a2.session_id.clone()),
            false,
            true,
            Some(false),
        )
        .await
        .unwrap();
        assert_eq!(
            state.capture_mode_for_window("win-a"),
            RdCaptureMode::Fullscreen
        );

        // Fullscreen active label tracks OS window focus strictly.
        assert_eq!(state.active_fullscreen_window_label(), None);
        state.note_window_focus("win-a", true);
        assert_eq!(
            state.active_fullscreen_window_label().as_deref(),
            Some("win-a")
        );
        state.note_window_focus("win-b", true);
        assert_eq!(state.active_fullscreen_window_label(), None);
        state.note_window_focus("win-a", true);
        assert_eq!(
            state.active_fullscreen_window_label().as_deref(),
            Some("win-a")
        );
        state.note_window_focus("win-a", false);
        assert_eq!(state.active_fullscreen_window_label(), None);

        // Clearing win-b leaves win-a untouched.
        set_input_capture(
            win_b.as_ref().window(),
            state.inner(),
            None,
            false,
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(state.capture_mode_for_window("win-b"), RdCaptureMode::Off);
        assert_eq!(
            state.capture_mode_for_window("win-a"),
            RdCaptureMode::Fullscreen
        );
        assert!(observer_calls.load(Ordering::SeqCst) > 0);

        remove_session(&sess_a.session_id);
        remove_session(&sess_a2.session_id);
        remove_session(&sess_b.session_id);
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
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(RD_INVALID_OPTIONS.into())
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
            ferryx_foundation::ipc_error::IpcErrorCode::Custom(RD_INVALID_OPTIONS.into())
        );
        let packet = build_wol_magic_packet(mac);
        assert_eq!(&packet[..6], &[0xFF; 6]);
        for i in 0..16 {
            assert_eq!(&packet[6 + i * 6..6 + (i + 1) * 6], &mac);
        }
    }

    #[tokio::test]
    async fn unknown_sessions_report_rd_not_found() {
        assert_not_found(stats(MISSING.into()).await.unwrap_err());
        assert_not_found(
            set_options(MISSING.into(), RdStreamOptionsUpdate::default())
                .await
                .unwrap_err(),
        );
        assert_not_found(set_audio(MISSING.into(), true, 0.5).await.unwrap_err());
        assert_not_found(
            set_audio_device(MISSING.into(), Some("Built-in".into()))
                .await
                .unwrap_err(),
        );
        assert_not_found(set_mic(MISSING.into(), true).await.unwrap_err());
        assert_not_found(set_mic_device(MISSING.into(), None).await.unwrap_err());
        assert_not_found(
            clipboard_send(MISSING.into(), "x".into())
                .await
                .unwrap_err(),
        );
        assert_not_found(
            surface_update_bounds(MISSING.into(), None, false)
                .await
                .unwrap_err(),
        );
        assert_not_found(surface_detach(MISSING.into()).await.unwrap_err());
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
            surface_attach(window.as_ref().window(), MISSING.into(), bounds)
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
            "shareGrantId": "ab12",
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
        assert_eq!(connect.share_grant_id.as_deref(), Some("ab12"));
        let empty: RdConnectOptions = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(empty.scale_mode.is_none() && empty.share_grant_id.is_none());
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
