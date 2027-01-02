//! Daemon-owned ferryx-rd remote desktop host and its two gateway routes.
//!
//! The host (`ferryx_rd_host::HostServer`) is a blocking, std-thread design, so it runs on one
//! dedicated thread and stops through `serve_with_stop`. It never runs a PIN bootstrap
//! (`bootstrap_pin = None`): a pairing is minted by `POST /api/v1/remote-desktop/pair` for a
//! device the owner already granted Machine scope, and returned inside the authenticated
//! tunnel. `GET /api/v1/remote-desktop/stream` bridges that tunnel to the host's loopback TCP and
//! UDP sockets, so the ferryx-rd TLS-PSK session stays end to end.
//!
//! Every method of [`RemoteDesktopHost`] may block (disk, thread joins); callers run it on a
//! blocking worker.

pub mod agent;
mod share;

pub use share::{
    owner_share_request, SHARE_HEADER, SHARE_ISSUE_ROUTE, SHARE_LIST_ROUTE, SHARE_REDEEM_ROUTE,
    SHARE_REVOKE_ROUTE,
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use ferryx_daemon_protocol::protocol::{
    RdAgentOp, RdHandoffRecord, RdHostMicSink, RdHostMicState, RdHostPending, RdHostSession,
    RdHostState,
};
use ferryx_paired_host::direct::datagram::{
    send_datagram_checked, DatagramChannelGuard, DatagramSendOutcome, DirectDatagramPeer,
};
use ferryx_paired_host_runtime::client::{RD_DGRAM_ID_HEADER, RD_DGRAM_OPT_IN_HEADER};
use ferryx_rd_app::share_grant::{ShareConnection, ShareGrantStore};
use ferryx_rd_host::guests::{GuestRegistry, HostEvent};
use ferryx_rd_host::mic_hub::MicMixerHub;
use ferryx_rd_host::worker_control::{
    WorkerControlClient, WorkerControlEndpoint, WorkerControlError, WorkerControlStatus,
};
use ferryx_rd_host::{HostConfig, HostServer, PairingRecord, PairingStore};
use ferryx_rd_proto::MicSinkState;
use ferryx_remote_core::auth::{DeviceAccessScope, DeviceInfo, DevicePermission};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const PAIR_ROUTE: &str = "/api/v1/remote-desktop/pair";
pub const STREAM_ROUTE: &str = "/api/v1/remote-desktop/stream";
pub const AGENT_ROUTE: &str = "/api/v1/remote-desktop/agent";
pub const HANDOFF_RESOLVE_ROUTE: &str = "/api/v1/remote-desktop/handoff/resolve";
/// Stream frame channel byte: a chunk of the TCP byte stream to the host's control port.
pub const CHANNEL_TCP: u8 = 0x01;
/// Stream frame channel byte: exactly one UDP datagram to or from the host's media port.
pub const CHANNEL_UDP: u8 = 0x02;
/// Largest TCP payload one stream frame carries; keeps a frame under the 64 KiB tunnel cap.
pub const MAX_TCP_CHUNK: usize = 60_000;
/// WebSocket message ceiling for the stream route (one channel byte plus the largest payload).
const MAX_STREAM_MESSAGE: usize = 64 * 1024;
/// Tauri event the GUI re-emits for a pending consent prompt.
pub const CONSENT_EVENT: &str = "rd-host-consent";
/// Tauri event the GUI re-emits whenever sessions or pending prompts change.
pub const STATE_CHANGED_EVENT: &str = "rd-host-state-changed";
/// Tauri event the GUI re-emits whenever the guests talking into the virtual microphone change:
/// `{activeGuests: string[]}`. The tray and the start notification follow it.
pub const MIC_EVENT: &str = "rd-host-mic";
/// Tauri event the GUI re-emits whenever an RD human handoff transitions (`pending`/`completed`/`cancelled`).
pub const HANDOFF_CHANGED_EVENT: &str = "rd-host-handoff-changed";
/// Bound on how long starting the host (capture probe, encoder setup, bind) may take.
const START_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a stream request waits for loopback to refuse a probe datagram to the running host's
/// UDP port. A refusal arrives at once on loopback; a live port never answers, so this is the
/// whole cost on the healthy path.
const UDP_PROBE_WAIT: Duration = Duration::from_millis(50);
/// How long one request waits for Windows to describe a capturable output (the secure desktop or
/// a display that is still waking up) before it fails. Inside [`START_TIMEOUT`].
#[cfg(target_os = "windows")]
const REQUEST_OUTPUT_WAIT: Duration = Duration::from_secs(20);
const SETTINGS_FILE: &str = "host-settings.json";
const PAIRINGS_FILE: &str = "host-pairings.json";

pub type RdEventSink = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;
pub type WorkerControlProbe = Arc<dyn Fn() -> Option<WorkerControlEndpoint> + Send + Sync>;
/// Describes the display the in-process host captures. It probes the capture stack (on Windows
/// a D3D11 device per try), so it runs only for a request that needs the host.
pub type HostConfigProbe = Arc<dyn Fn(PairingStore) -> Result<HostConfig, String> + Send + Sync>;

/// Fast health check run before serving an already-started in-process host,
/// catching a revoked permission or detached macOS Aqua GUI session without
/// waiting for a viewer handshake to reset.
pub type CaptureHealthProbe = Arc<dyn Fn() -> Result<(), RdError> + Send + Sync>;

/// Maps a stringified host startup error to its typed RD gateway error code.
pub fn classify_host_error_code(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if lower.contains("screen recording") || lower.contains("permission denied") {
        "RD_PERMISSION_DENIED"
    } else if lower.contains("display session is unavailable")
        || lower.contains("rd_display_session_unavailable")
    {
        "RD_DISPLAY_SESSION_UNAVAILABLE"
    } else if lower.contains("no display is available") || lower.contains("rd_no_display") {
        "RD_NO_DISPLAY"
    } else {
        "RD_HOST_UNAVAILABLE"
    }
}

/// A typed failure; `code` reaches the GUI as the IPC error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdError {
    pub code: &'static str,
    pub message: String,
    /// The structured part of an agent failure (`reason`, `next`, `applied`).
    pub details: Option<serde_json::Map<String, serde_json::Value>>,
}

impl RdError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    fn status(&self) -> StatusCode {
        match self.code {
            "INVALID_REQUEST" => StatusCode::BAD_REQUEST,
            "RD_HOST_DISABLED"
            | "RD_AGENT_DISABLED"
            | "RD_INPUT_DISABLED"
            | "RD_CLIPBOARD_DISABLED"
            | "RD_DRIVER_REQUIRED"
            | "RD_DRIVER_BUSY"
            | "RD_DRIVER_EXPIRED"
            | "RD_HANDOFF_ACTIVE"
            | "RD_SHARE_LIMIT"
            | "RD_SHARE_UNSUPPORTED" => StatusCode::CONFLICT,
            "RD_PERMISSION_DENIED" | "RD_SHARE_REFUSED" | "RD_SHARE_RELAY_REQUIRED" => {
                StatusCode::FORBIDDEN
            }
            "RD_HOST_UNAVAILABLE"
            | "RD_NO_DISPLAY"
            | "RD_NO_FRAME"
            | "RD_DISPLAY_SESSION_UNAVAILABLE"
            | "RD_SESSION_DISCONNECTED" => StatusCode::SERVICE_UNAVAILABLE,
            "RD_NOT_FOUND" => StatusCode::NOT_FOUND,
            "RD_SCREENSHOT_TOO_LARGE" => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// The pairing the `/pair` route hands a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairGrant {
    pub pairing_id: String,
    pub key_b64: String,
    pub host_name: String,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostSettings {
    enabled: bool,
    allow_input: bool,
    allow_clipboard: bool,
    /// Whether guests may talk into the virtual microphone. On by default.
    #[serde(default = "default_true")]
    allow_microphone: bool,
    /// Whether coding agents may inspect and control this desktop (`remoteDesktopAgentV1`).
    #[serde(default = "default_true")]
    allow_agent_control: bool,
}

impl Default for HostSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_input: true,
            allow_clipboard: true,
            allow_microphone: true,
            allow_agent_control: true,
        }
    }
}

struct Running {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    registry: Arc<GuestRegistry>,
    tcp: SocketAddr,
    udp: SocketAddr,
    host_name: String,
}

#[derive(Default)]
struct Inner {
    loaded: bool,
    settings: HostSettings,
    running: Option<Running>,
    error: Option<String>,
}

pub struct RemoteDesktopHost {
    dir: Option<PathBuf>,
    inner: Mutex<Inner>,
    allow_input: Arc<AtomicBool>,
    allow_clipboard: Arc<AtomicBool>,
    allow_microphone: Arc<AtomicBool>,
    allow_agent_control: Arc<AtomicBool>,
    agent_service: Arc<agent::RdAgentService>,
    share_grants: ShareGrantStore,
    /// The virtual-microphone mixer of the in-process host. It outlives host restarts, so the
    /// sink state and the change listener survive them.
    mic_hub: Arc<MicMixerHub>,
    sink: Arc<RwLock<Option<RdEventSink>>>,
    external_worker_probe: Arc<RwLock<WorkerControlProbe>>,
    /// Keeps the external worker's microphone watcher alive; dropping the host ends it.
    worker_mic_watch: OnceLock<std::sync::mpsc::Sender<()>>,
    worker_possible: AtomicBool,
    /// Whether the external worker last said that guests may talk into its microphone; `None`
    /// until it answers. After a failed revoke it still may, whatever the owner's settings say.
    worker_mic: Mutex<Option<bool>>,
    talkers: Arc<MicTalkers>,
    config_probe: RwLock<HostConfigProbe>,
    capture_health_probe: RwLock<CaptureHealthProbe>,
    /// Test-only loopback endpoints standing in for a running host (no capture needed).
    #[cfg(any(test, feature = "test-support"))]
    test_endpoints: Mutex<Option<(SocketAddr, SocketAddr)>>,
}

fn default_capture_health_probe() -> CaptureHealthProbe {
    #[cfg(target_os = "macos")]
    {
        Arc::new(|| {
            ferryx_rd_host::ScreenCapture::host_capture_health()
                .map_err(|error| RdError::new(error.error_code(), error.to_string()))
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(|| Ok(()))
    }
}

fn default_worker_control_probe() -> WorkerControlProbe {
    #[cfg(target_os = "windows")]
    {
        Arc::new(ferryx_rd_host::service_windows::read_session_worker_control)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Arc::new(|| None)
    }
}

/// `<Ferryx data dir>/remote-desktop`.
pub fn default_dir() -> Option<PathBuf> {
    ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join("remote-desktop"))
}

/// The pairing id a device's record lives under. Derived, so a device always gets the same
/// record back, and bounded to a TLS-PSK identity-safe alphabet and length.
pub fn pairing_id_for_device(device_id: &str) -> String {
    use sha2::Digest;
    use std::fmt::Write as _;
    let digest = sha2::Sha256::digest(device_id.as_bytes());
    let mut id = String::from("FERRYX-");
    for byte in &digest[..16] {
        let _ = write!(id, "{byte:02X}");
    }
    id
}

/// Returns the device's stored pairing, minting and saving one on first use.
pub fn pairing_for_device(
    store: &PairingStore,
    device_id: &str,
    device_name: &str,
) -> Result<PairingRecord, RdError> {
    let id = pairing_id_for_device(device_id);
    if let Some(record) = store.load(&id).map_err(store_error)? {
        store
            .set_authorization(&record.id, ferryx_rd_proto::PairingTrust::Owner, None)
            .map_err(store_error)?;
        return Ok(record);
    }
    let record = new_pairing_record(id, device_name);
    store.save(record.clone()).map_err(store_error)?;
    store
        .set_authorization(&record.id, ferryx_rd_proto::PairingTrust::Owner, None)
        .map_err(store_error)?;
    Ok(record)
}

/// A record with a fresh key, not saved yet.
fn new_pairing_record(id: String, name: &str) -> PairingRecord {
    let mut key = [0_u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut key);
    PairingRecord {
        id,
        name: name.to_owned(),
        key,
        added_at_unix_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0),
    }
}

fn pair_grant(record: PairingRecord, host_name: String) -> PairGrant {
    use base64::Engine as _;
    PairGrant {
        pairing_id: record.id,
        key_b64: base64::engine::general_purpose::STANDARD.encode(record.key),
        host_name,
    }
}

fn store_error(error: ferryx_rd_host::session::SessionError) -> RdError {
    RdError::new(
        "IO_ERROR",
        format!("remote desktop pairing store failed: {error}"),
    )
}

impl RemoteDesktopHost {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self::with_mic_hub(dir, Arc::new(MicMixerHub::system()))
    }

    fn with_mic_hub(dir: Option<PathBuf>, mic_hub: Arc<MicMixerHub>) -> Self {
        let defaults = HostSettings::default();
        let sink = Arc::new(RwLock::new(None));
        let talkers = Arc::new(MicTalkers {
            hub: Arc::downgrade(&mic_hub),
            sink: Arc::clone(&sink),
            state: Mutex::default(),
        });
        install_mic_listener(&mic_hub, Arc::clone(&talkers));
        let agent_service = Arc::new(agent::RdAgentService::new(Arc::clone(&sink)));
        Self {
            dir,
            inner: Mutex::new(Inner::default()),
            allow_input: Arc::new(AtomicBool::new(defaults.allow_input)),
            allow_clipboard: Arc::new(AtomicBool::new(defaults.allow_clipboard)),
            allow_microphone: Arc::new(AtomicBool::new(defaults.allow_microphone)),
            allow_agent_control: Arc::new(AtomicBool::new(defaults.allow_agent_control)),
            agent_service,
            share_grants: ShareGrantStore::default(),
            mic_hub,
            sink,
            external_worker_probe: Arc::new(RwLock::new(default_worker_control_probe())),
            worker_mic_watch: OnceLock::new(),
            // Only the Windows service runs sessions outside this process.
            worker_possible: AtomicBool::new(cfg!(windows)),
            worker_mic: Mutex::new(None),
            talkers,
            config_probe: RwLock::new(Arc::new(host_config) as HostConfigProbe),
            capture_health_probe: RwLock::new(default_capture_health_probe()),
            #[cfg(any(test, feature = "test-support"))]
            test_endpoints: Mutex::new(None),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_host_config_probe(&self, probe: HostConfigProbe) {
        *self.config_probe.write() = probe;
        *self.capture_health_probe.write() = Arc::new(|| Ok(()));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_capture_health_probe(&self, probe: CaptureHealthProbe) {
        *self.capture_health_probe.write() = probe;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_endpoints(&self, tcp: SocketAddr, udp: SocketAddr) {
        *self.test_endpoints.lock() = Some((tcp, udp));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_worker_control_probe(&self, probe: WorkerControlProbe) {
        *self.external_worker_probe.write() = probe;
        self.worker_possible.store(true, Ordering::SeqCst);
    }

    pub async fn is_capable(&self) -> bool {
        let (enabled, running) = {
            let mut inner = self.inner.lock();
            self.ensure_loaded(&mut inner);
            (inner.settings.enabled, inner.running.is_some())
        };
        if !enabled {
            return false;
        }
        if running {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            return ferryx_foundation::blocking::run_blocking(|| {
                Ok(ferryx_rd_host::session::HostConfig::linux_probe_capable())
            })
            .await
            .unwrap_or(false);
        }
        #[cfg(not(target_os = "linux"))]
        {
            true
        }
    }

    pub fn set_event_sink(&self, sink: RdEventSink) {
        *self.sink.write() = Some(sink);
        if self.worker_possible.load(Ordering::SeqCst) {
            self.worker_mic_watch.get_or_init(|| {
                watch_worker_mic(
                    Arc::clone(&self.external_worker_probe),
                    Arc::clone(&self.talkers),
                )
            });
        }
    }

    fn dir(&self) -> Result<&PathBuf, RdError> {
        self.dir
            .as_ref()
            .ok_or_else(|| RdError::new("IO_ERROR", "the Ferryx data directory is unavailable"))
    }

    fn store(&self) -> Result<PairingStore, RdError> {
        Ok(PairingStore::new(self.dir()?.join(PAIRINGS_FILE)))
    }

    fn ensure_loaded(&self, inner: &mut Inner) {
        if inner.loaded {
            return;
        }
        inner.loaded = true;
        let Some(dir) = self.dir.as_ref() else {
            return;
        };
        match std::fs::read(dir.join(SETTINGS_FILE)) {
            Ok(bytes) => match serde_json::from_slice::<HostSettings>(&bytes) {
                Ok(settings) => inner.settings = settings,
                Err(error) => tracing::warn!(%error, "ignoring unreadable remote desktop settings"),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "remote desktop settings read failed"),
        }
        self.allow_input
            .store(inner.settings.allow_input, Ordering::SeqCst);
        self.allow_clipboard
            .store(inner.settings.allow_clipboard, Ordering::SeqCst);
        self.allow_microphone
            .store(inner.settings.allow_microphone, Ordering::SeqCst);
        self.allow_agent_control
            .store(inner.settings.allow_agent_control, Ordering::SeqCst);
    }

    pub fn share_grants(&self) -> &ShareGrantStore {
        &self.share_grants
    }

    pub fn agent_service(&self) -> &Arc<agent::RdAgentService> {
        &self.agent_service
    }

    /// Snapshot of `(enabled, allow_agent_control, allow_input, allow_clipboard)` for `RdAgentService`.
    pub fn agent_policy(&self) -> (bool, bool, bool, bool) {
        let mut inner = self.inner.lock();
        self.ensure_loaded(&mut inner);
        (
            inner.settings.enabled,
            inner.settings.allow_agent_control,
            inner.settings.allow_input,
            inner.settings.allow_clipboard,
        )
    }

    pub fn kick_agent(&self) -> RdHostState {
        self.agent_service.kick_sync();
        self.state()
    }

    pub fn resolve_handoff(
        &self,
        request_id: Option<&str>,
        outcome: Option<&str>,
        resolved_by: &str,
    ) -> Result<(RdHandoffRecord, RdHostState), RdError> {
        let record = self
            .agent_service
            .resolve_handoff(request_id, outcome, resolved_by)?;
        Ok((record, self.state()))
    }

    pub async fn execute_agent_op(
        self: &Arc<Self>,
        caller: agent::RdAgentCaller,
        op: RdAgentOp,
    ) -> Result<serde_json::Value, RdError> {
        self.agent_service.execute(self, caller, op).await
    }

    fn save_settings(&self, settings: HostSettings) -> Result<(), RdError> {
        let dir = self.dir()?;
        let io = |error: std::io::Error| {
            RdError::new(
                "IO_ERROR",
                format!("saving remote desktop settings failed: {error}"),
            )
        };
        std::fs::create_dir_all(dir).map_err(io)?;
        let bytes = serde_json::to_vec_pretty(&settings)
            .map_err(|error| RdError::new("IO_ERROR", error.to_string()))?;
        let temporary = dir.join(format!("{SETTINGS_FILE}.tmp"));
        std::fs::write(&temporary, bytes).map_err(io)?;
        std::fs::rename(&temporary, dir.join(SETTINGS_FILE)).map_err(io)
    }

    fn probe_external_worker(&self) -> Option<(WorkerControlEndpoint, WorkerControlStatus)> {
        let probe = Arc::clone(&self.external_worker_probe.read());
        let Some(endpoint) = probe() else {
            *self.worker_mic.lock() = Some(false);
            return None;
        };
        match WorkerControlClient::status(&endpoint) {
            Ok(status) => {
                *self.worker_mic.lock() = Some(status.allow_microphone);
                Some((endpoint, status))
            }
            Err(error) => {
                // Nobody listens there any more. Any other failure leaves a worker that may still
                // run, with the microphone as it last was.
                if error.code == "UNREACHABLE" {
                    *self.worker_mic.lock() = Some(false);
                }
                tracing::debug!(
                    code = %error.code,
                    message = %error.message,
                    "external remote desktop worker unavailable; falling back to in-process host"
                );
                None
            }
        }
    }

    /// Hands the worker what guests may do; `disconnect` also ends its sessions.
    fn push_worker_policy(
        &self,
        endpoint: &WorkerControlEndpoint,
        settings: HostSettings,
        disconnect: bool,
    ) -> Result<WorkerControlStatus, WorkerControlError> {
        let updated = WorkerControlClient::set_policy(
            endpoint,
            settings.allow_input,
            settings.allow_clipboard,
            settings.allow_microphone,
            disconnect,
        )?;
        *self.worker_mic.lock() = Some(updated.allow_microphone);
        Ok(updated)
    }

    /// Hosting is off: the worker allows nothing and ends its sessions.
    fn disable_worker(&self, endpoint: &WorkerControlEndpoint) {
        let nothing = HostSettings {
            enabled: false,
            allow_input: false,
            allow_clipboard: false,
            allow_microphone: false,
            allow_agent_control: false,
        };
        if let Err(error) = self.push_worker_policy(endpoint, nothing, true) {
            tracing::warn!(
                code = %error.code,
                message = %error.message,
                "disabling external remote desktop worker failed"
            );
        }
    }

    /// Whether guests may be able to talk into the worker's microphone. One that has not answered
    /// yet may have kept a grant from before this daemon started.
    fn worker_mic_on(&self) -> bool {
        let answered = *self.worker_mic.lock();
        answered.unwrap_or_else(|| self.worker_possible.load(Ordering::SeqCst))
    }

    /// Fails when `settings` take the microphone away and the worker did not confirm it.
    fn confirm_mic_revoked(&self, settings: HostSettings) -> Result<(), RdError> {
        if (settings.enabled && settings.allow_microphone) || !self.worker_mic_on() {
            return Ok(());
        }
        Err(RdError::new(
            "RD_HOST_MIC_REVOKE_FAILED",
            "The remote desktop service did not turn the microphone off, so viewers may still be able to talk into this machine. Try again, or restart this machine.",
        ))
    }

    fn sync_external_policy(
        &self,
        endpoint: &WorkerControlEndpoint,
        status: WorkerControlStatus,
        settings: HostSettings,
    ) -> WorkerControlStatus {
        if status.allow_input == settings.allow_input
            && status.allow_clipboard == settings.allow_clipboard
            && status.allow_microphone == settings.allow_microphone
        {
            return status;
        }
        match self.push_worker_policy(endpoint, settings, false) {
            Ok(updated) => updated,
            Err(error) => {
                tracing::warn!(
                    code = %error.code,
                    message = %error.message,
                    "syncing policy to external remote desktop worker failed"
                );
                status
            }
        }
    }

    fn snapshot_from_worker(
        &self,
        settings: HostSettings,
        status: WorkerControlStatus,
    ) -> RdHostState {
        let mut mic = self.mic_state();
        // The worker owns the microphone guests talk into; one that predates microphones has
        // none, and the driver itself is machine-wide, so the local probe stands in.
        if let Some(worker_mic) = &status.mic {
            if let Ok(sink) = MicSinkState::try_from(worker_mic.sink) {
                mic.sink = mic_sink(sink);
            }
            self.talkers
                .publish(Some(worker_mic.active_guests.clone()), None);
        } else {
            self.talkers.publish(Some(Vec::new()), None);
        }
        mic.active_guests = self.talkers.names();
        RdHostState {
            enabled: settings.enabled,
            running: settings.enabled,
            allow_input: settings.allow_input,
            allow_clipboard: settings.allow_clipboard,
            allow_microphone: self.guests_may_talk(settings),
            mic: Some(mic),
            allow_agent_control: settings.allow_agent_control,
            agent_lease: self.agent_service.active_lease_summary(),
            agent_handoff: self.agent_service.current_handoff(),
            sessions: status
                .sessions
                .into_iter()
                .map(|session| RdHostSession {
                    session_id: session.session_id,
                    client_name: session.client_name,
                })
                .collect(),
            pending: status
                .pending
                .into_iter()
                .map(|request| RdHostPending {
                    request_id: request.request_id,
                    client_name: request.client_name,
                })
                .collect(),
            error: None,
        }
    }

    /// Reconciles an external session worker at daemon boot. The in-process host is not started
    /// here: it starts on the first request that needs it (`pair`, `pair_local`, `endpoints`), so
    /// an idle daemon probes no display and runs no accept loop.
    pub fn restore(&self) {
        let mut inner = self.inner.lock();
        self.ensure_loaded(&mut inner);
        if let Some((endpoint, status)) = self.probe_external_worker() {
            Self::stop_locked(&mut inner);
            inner.error = None;
            if inner.settings.enabled {
                let _ = self.sync_external_policy(&endpoint, status, inner.settings);
            } else if status.allow_input
                || status.allow_clipboard
                || status.allow_microphone
                || !status.sessions.is_empty()
            {
                self.disable_worker(&endpoint);
            }
        }
    }

    /// Reading the state probes the virtual microphone again, so a driver installed or removed
    /// outside the app shows up, and every guest's `MicStatus` follows. Blocks, briefly.
    pub fn state(&self) -> RdHostState {
        self.mic_hub.refresh_sink_state();
        let mut inner = self.inner.lock();
        self.ensure_loaded(&mut inner);
        if inner.settings.enabled {
            if let Some((endpoint, status)) = self.probe_external_worker() {
                Self::stop_locked(&mut inner);
                inner.error = None;
                // The talker watcher polls plain status, so only this read makes the worker
                // probe again. A worker that predates microphones refuses; its status stands.
                let status = match WorkerControlClient::refresh_mic(&endpoint) {
                    Ok(refreshed) => refreshed,
                    Err(error) => {
                        tracing::warn!(
                            code = %error.code,
                            message = %error.message,
                            "refreshing the external remote desktop worker's microphone failed"
                        );
                        status
                    }
                };
                let status = self.sync_external_policy(&endpoint, status, inner.settings);
                return self.snapshot_from_worker(inner.settings, status);
            }
        } else if self.worker_mic_on() {
            // Turning hosting off may not have reached the worker's microphone; try again.
            if let Some((endpoint, _)) = self.probe_external_worker() {
                self.disable_worker(&endpoint);
            }
        }
        self.snapshot(&inner)
    }

    /// What the owner allows, or what the external worker still allows after a failed revoke.
    fn guests_may_talk(&self, settings: HostSettings) -> bool {
        settings.allow_microphone || self.worker_mic_on()
    }

    /// The in-process host's virtual microphone. `installable` and `notice` belong to the GUI,
    /// which owns the bundled driver and the administrator prompt. Callers hold `inner`, so this
    /// asks the audio service only through the hub's bounded probe.
    fn mic_state(&self) -> RdHostMicState {
        RdHostMicState {
            sink: mic_sink(self.mic_hub.sink_state()),
            active_guests: self.talkers.names(),
            installed_version: self.mic_hub.driver_version(),
            bundled_version: ferryx_rd_host::virtual_mic::required_driver_version(),
            installable: false,
            notice: None,
            daemon_outdated: false,
        }
    }

    fn snapshot(&self, inner: &Inner) -> RdHostState {
        let (sessions, pending) = match &inner.running {
            Some(running) => (
                running
                    .registry
                    .sessions()
                    .into_iter()
                    .map(|session| RdHostSession {
                        session_id: session.id,
                        client_name: session.name,
                    })
                    .collect(),
                running
                    .registry
                    .pending_requests()
                    .into_iter()
                    .map(|request| RdHostPending {
                        request_id: request.id,
                        client_name: request.name,
                    })
                    .collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        RdHostState {
            enabled: inner.settings.enabled,
            // An enabled host that has not been asked for yet is ready to start on demand, so it
            // reports running until a start fails.
            running: inner.running.is_some() || (inner.settings.enabled && inner.error.is_none()),
            allow_input: inner.settings.allow_input,
            allow_clipboard: inner.settings.allow_clipboard,
            sessions,
            pending,
            error: inner.error.clone(),
            allow_microphone: self.guests_may_talk(inner.settings),
            mic: Some(self.mic_state()),
            allow_agent_control: inner.settings.allow_agent_control,
            agent_lease: self.agent_service.active_lease_summary(),
            agent_handoff: self.agent_service.current_handoff(),
        }
    }

    pub fn set(
        &self,
        enabled: bool,
        allow_input: bool,
        allow_clipboard: bool,
        allow_microphone: bool,
    ) -> Result<RdHostState, RdError> {
        self.set_with_agent(
            enabled,
            allow_input,
            allow_clipboard,
            allow_microphone,
            None,
        )
    }

    pub fn set_with_agent(
        &self,
        enabled: bool,
        allow_input: bool,
        allow_clipboard: bool,
        allow_microphone: bool,
        allow_agent_control: Option<bool>,
    ) -> Result<RdHostState, RdError> {
        if !allow_microphone {
            // Before the lock, which a slow request may hold: a revoke never waits for one.
            self.allow_microphone.store(false, Ordering::SeqCst);
        }
        let (result, kicked_session) = {
            let mut inner = self.inner.lock();
            self.ensure_loaded(&mut inner);
            if allow_microphone && self.worker_mic.lock().is_none() {
                self.probe_external_worker();
            }
            // While the worker lets guests talk without the owner's grant, host settings show the
            // microphone as on, so a request for "on" only repeats what they show. A new grant can
            // come only after they showed it off.
            let allow_microphone =
                allow_microphone && (inner.settings.allow_microphone || !self.worker_mic_on());
            if !allow_microphone {
                // Loading may have just restored a saved grant, and saving can fail; a revoke holds
                // either way.
                self.allow_microphone.store(false, Ordering::SeqCst);
                inner.settings.allow_microphone = false;
            }
            let allow_agent_control =
                allow_agent_control.unwrap_or(inner.settings.allow_agent_control);
            let settings = HostSettings {
                enabled,
                allow_input,
                allow_clipboard,
                allow_microphone,
                allow_agent_control,
            };
            self.save_settings(settings)?;
            inner.settings = settings;
            self.allow_input.store(allow_input, Ordering::SeqCst);
            self.allow_clipboard
                .store(allow_clipboard, Ordering::SeqCst);
            self.allow_microphone
                .store(allow_microphone, Ordering::SeqCst);
            self.allow_agent_control
                .store(allow_agent_control, Ordering::SeqCst);
            // Phase 1 only (non-blocking) under `inner`: drops lease and extracts warm session so
            // snapshots immediately show no active lease while thread joins happen after unlock.
            let kicked_session = if !enabled || !allow_agent_control {
                self.agent_service.begin_kick_sync()
            } else {
                None
            };
            if enabled {
                if let Some((endpoint, status)) = self.probe_external_worker() {
                    Self::stop_locked(&mut inner);
                    inner.error = None;
                    let updated = match self.push_worker_policy(&endpoint, settings, false) {
                        Ok(updated) => updated,
                        Err(error) => {
                            tracing::warn!(
                                code = %error.code,
                                message = %error.message,
                                "updating policy on external remote desktop worker failed"
                            );
                            status
                        }
                    };
                    let snap = self.snapshot_from_worker(inner.settings, updated);
                    let res = self.confirm_mic_revoked(settings).map(|()| snap);
                    (res, kicked_session)
                } else {
                    if inner.running.is_none() {
                        // The next request starts the host; a stale failure must not mark it stopped.
                        inner.error = None;
                    }
                    let snap = self.snapshot(&inner);
                    let res = self.confirm_mic_revoked(settings).map(|()| snap);
                    (res, kicked_session)
                }
            } else {
                Self::stop_locked(&mut inner);
                inner.error = None;
                if let Some((endpoint, _)) = self.probe_external_worker() {
                    self.disable_worker(&endpoint);
                }
                let snap = self.snapshot(&inner);
                let res = self.confirm_mic_revoked(settings).map(|()| snap);
                (res, kicked_session)
            }
        };
        if kicked_session.is_some() {
            self.agent_service.finish_kick_sync(kicked_session);
        }
        result
    }

    pub fn respond(&self, request_id: &str, approve: bool) -> Result<RdHostState, RdError> {
        let mut inner = self.inner.lock();
        self.ensure_loaded(&mut inner);
        if inner.settings.enabled {
            if let Some((endpoint, _)) = self.probe_external_worker() {
                match WorkerControlClient::respond(&endpoint, request_id, approve) {
                    Ok((true, status)) => {
                        Self::stop_locked(&mut inner);
                        inner.error = None;
                        return Ok(self.snapshot_from_worker(inner.settings, status));
                    }
                    Ok((false, _)) => {
                        return Err(RdError::new(
                            "RD_NOT_FOUND",
                            "the remote desktop request is no longer pending",
                        ));
                    }
                    Err(error) if matches!(error.code.as_str(), "UNREACHABLE" | "EOF") => {
                        tracing::warn!(
                            code = %error.code,
                            message = %error.message,
                            "external remote desktop worker unreachable during respond"
                        );
                    }
                    Err(error) => {
                        return Err(RdError::new("RD_HOST_UNAVAILABLE", error.message));
                    }
                }
            }
        }
        let answered = inner.running.as_ref().is_some_and(|running| {
            running.registry.respond(
                request_id,
                approve.then_some(ferryx_rd_proto::PairingTrust::Owner),
            )
        });
        if !answered {
            return Err(RdError::new(
                "RD_NOT_FOUND",
                "the remote desktop request is no longer pending",
            ));
        }
        Ok(self.snapshot(&inner))
    }

    /// The device's pairing, minted on first use. Refused unless the host is enabled and running.
    pub fn pair(&self, device_id: &str, device_name: &str) -> Result<PairGrant, RdError> {
        let host_name = {
            let mut inner = self.inner.lock();
            self.ensure_loaded(&mut inner);
            if !inner.settings.enabled {
                return Err(RdError::new(
                    "RD_HOST_DISABLED",
                    "remote desktop hosting is off",
                ));
            }
            if let Some((endpoint, status)) = self.probe_external_worker() {
                Self::stop_locked(&mut inner);
                inner.error = None;
                let _ = self.sync_external_policy(&endpoint, status, inner.settings);
                let pairing_id = pairing_id_for_device(device_id);
                match WorkerControlClient::ensure_pairing(&endpoint, &pairing_id, device_name) {
                    Ok(grant) => {
                        use base64::Engine as _;
                        return Ok(PairGrant {
                            pairing_id: grant.pairing_id,
                            key_b64: base64::engine::general_purpose::STANDARD.encode(grant.key),
                            host_name: grant.host_name,
                        });
                    }
                    Err(error) if matches!(error.code.as_str(), "UNREACHABLE" | "EOF") => {
                        tracing::warn!(
                            code = %error.code,
                            message = %error.message,
                            "external remote desktop worker dropped during pair; falling back to in-process host"
                        );
                    }
                    Err(error) => {
                        return Err(RdError::new("IO_ERROR", error.message));
                    }
                }
            }
            let running = self.running_locked(&mut inner)?;
            running.host_name.clone()
        };
        let record = pairing_for_device(&self.store()?, device_id, device_name)?;
        Ok(pair_grant(record, host_name))
    }

    /// The share's own pairing, limited to its scope and lifetime.
    fn pair_share(&self, share: &ShareConnection, viewer_name: &str) -> Result<PairGrant, RdError> {
        let mut inner = self.inner.lock();
        self.ensure_loaded(&mut inner);
        if !inner.settings.enabled {
            return Err(RdError::new(
                "RD_HOST_DISABLED",
                "remote desktop hosting is off",
            ));
        }
        if self.probe_external_worker().is_some() {
            // Its control protocol mints owner pairings only.
            return Err(RdError::new(
                "RD_SHARE_UNSUPPORTED",
                "the remote desktop service on this machine cannot host shares",
            ));
        }
        let host_name = self.running_locked(&mut inner)?.host_name.clone();
        // `end_share` takes the same lock, so a share that ended meanwhile leaves no pairing.
        share.authorize_view()?;
        let record = share::pairing_for_share(&self.store()?, share, viewer_name)?;
        Ok(pair_grant(record, host_name))
    }

    /// Drops an ended share's pairing and disconnects its sessions.
    fn end_share(&self, grant_id: &str) {
        let pairing_id = share::pairing_id(grant_id);
        let inner = self.inner.lock();
        if let Err(error) = self
            .store()
            .and_then(|store| store.revoke(&pairing_id).map_err(store_error))
        {
            tracing::warn!(error = %error.message, "dropping an ended share's pairing failed");
        }
        if let Some(running) = &inner.running {
            for session in running.registry.sessions() {
                if session.pairing_id == pairing_id {
                    running.registry.kick(&session.id);
                }
            }
        }
    }

    /// Drops the pairings of shares from before this process, whose grants went with it.
    fn forget_stale_shares(&self, store: &PairingStore) -> Result<(), RdError> {
        for record in store.load_all().map_err(store_error)? {
            if share::grant_of_pairing(&record.id)
                .is_some_and(|grant_id| !self.share_grants.is_live(grant_id))
            {
                store.revoke(&record.id).map_err(store_error)?;
            }
        }
        Ok(())
    }

    /// Mints a local loopback pairing and returns `(grant, tcp_port, udp_port)` for `rd-bridge`.
    pub fn pair_local(&self, device_name: &str) -> Result<(PairGrant, u16, u16), RdError> {
        let label = if device_name.trim().is_empty() {
            "SSH Client"
        } else {
            device_name.trim()
        };
        let (host_name, tcp_port, udp_port) = {
            let mut inner = self.inner.lock();
            self.ensure_loaded(&mut inner);
            if !inner.settings.enabled {
                return Err(RdError::new(
                    "RD_HOST_DISABLED",
                    "remote desktop hosting is off",
                ));
            }
            if let Some((endpoint, status)) = self.probe_external_worker() {
                Self::stop_locked(&mut inner);
                inner.error = None;
                let _ = self.sync_external_policy(&endpoint, status, inner.settings);
                let pairing_id = pairing_id_for_device("ssh-local");
                match WorkerControlClient::ensure_pairing(&endpoint, &pairing_id, label) {
                    Ok(grant) => {
                        use base64::Engine as _;
                        return Ok((
                            PairGrant {
                                pairing_id: grant.pairing_id,
                                key_b64: base64::engine::general_purpose::STANDARD
                                    .encode(grant.key),
                                host_name: grant.host_name,
                            },
                            grant.tcp_port,
                            grant.udp_port,
                        ));
                    }
                    Err(error) if matches!(error.code.as_str(), "UNREACHABLE" | "EOF") => {
                        tracing::warn!(
                            code = %error.code,
                            message = %error.message,
                            "external remote desktop worker dropped during pair_local; falling back to in-process host"
                        );
                    }
                    Err(error) => {
                        return Err(RdError::new("IO_ERROR", error.message));
                    }
                }
            }
            let running = self.running_locked(&mut inner)?;
            (
                running.host_name.clone(),
                running.tcp.port(),
                running.udp.port(),
            )
        };
        let record = pairing_for_device(&self.store()?, "ssh-local", label)?;
        Ok((pair_grant(record, host_name), tcp_port, udp_port))
    }

    /// Drops a revoked device's pairing so its key stops authenticating at once.
    pub fn revoke_device(&self, device_id: &str) {
        self.share_grants.revoke_viewer(device_id);
        let pairing_id = pairing_id_for_device(device_id);
        if let Some((endpoint, _)) = self.probe_external_worker() {
            if let Err(error) = WorkerControlClient::revoke_pairing(&endpoint, &pairing_id) {
                tracing::warn!(
                    code = %error.code,
                    message = %error.message,
                    "revoking remote desktop pairing on external worker failed"
                );
            }
        }
        let Ok(store) = self.store() else {
            return;
        };
        if let Err(error) = store.revoke(&pairing_id) {
            tracing::warn!(%error, "dropping a revoked device's remote desktop pairing failed");
        }
    }

    /// Loopback TCP and UDP endpoints of the running host.
    pub fn endpoints(&self) -> Result<(SocketAddr, SocketAddr), RdError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(endpoints) = *self.test_endpoints.lock() {
            return Ok(endpoints);
        }
        let mut inner = self.inner.lock();
        self.ensure_loaded(&mut inner);
        if !inner.settings.enabled {
            return Err(RdError::new(
                "RD_HOST_DISABLED",
                "remote desktop hosting is off",
            ));
        }
        if let Some((endpoint, status)) = self.probe_external_worker() {
            Self::stop_locked(&mut inner);
            inner.error = None;
            let status = self.sync_external_policy(&endpoint, status, inner.settings);
            return Ok((
                SocketAddr::from((Ipv4Addr::LOCALHOST, status.tcp_port)),
                SocketAddr::from((Ipv4Addr::LOCALHOST, status.udp_port)),
            ));
        }
        if inner.running.is_some() {
            let probe = Arc::clone(&self.capture_health_probe.read());
            if let Err(error) = probe() {
                tracing::warn!(
                    code = error.code,
                    message = %error.message,
                    "running remote desktop host failed capture health preflight; stopping stale host"
                );
                Self::stop_locked(&mut inner);
                inner.error = Some(error.message.clone());
                return Err(error);
            }
        }
        // The host can lose its UDP socket while TCP keeps accepting: macOS detached it from the
        // kernel on a machine where the port stayed free and every datagram to it was refused.
        // The stream bridge then failed on the first datagram and the viewer reconnected forever
        // into the same dead port, so a stream request rebinds a host whose UDP port is refused.
        if let Some(udp) = inner.running.as_ref().map(|running| running.udp) {
            if loopback_udp_refused(udp.port(), UDP_PROBE_WAIT) {
                tracing::warn!(
                    udp_port = udp.port(),
                    "remote desktop host UDP port refuses datagrams; restarting the host"
                );
                Self::stop_locked(&mut inner);
            }
        }
        let running = self.running_locked(&mut inner)?;
        let loopback = |addr: SocketAddr| SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port()));
        Ok((loopback(running.tcp), loopback(running.udp)))
    }

    /// The running host, started first if it is not.
    fn running_locked<'a>(&self, inner: &'a mut Inner) -> Result<&'a Running, RdError> {
        if inner.running.is_none() {
            self.start_locked(inner);
        }
        inner.running.as_ref().ok_or_else(|| {
            let message = inner
                .error
                .clone()
                .unwrap_or_else(|| "remote desktop host is not running".into());
            RdError::new(classify_host_error_code(&message), message)
        })
    }

    fn start_locked(&self, inner: &mut Inner) {
        match self.store().and_then(|store| {
            self.forget_stale_shares(&store)?;
            spawn_host(
                store,
                Arc::clone(&self.config_probe.read()),
                HostGrants {
                    allow_input: Arc::clone(&self.allow_input),
                    allow_clipboard: Arc::clone(&self.allow_clipboard),
                    allow_microphone: Arc::clone(&self.allow_microphone),
                    mic_hub: Arc::clone(&self.mic_hub),
                },
                Arc::clone(&self.sink),
            )
        }) {
            Ok(running) => {
                inner.running = Some(running);
                inner.error = None;
            }
            Err(error) => {
                tracing::warn!(error = %error.message, "remote desktop host failed to start");
                inner.error = Some(error.message);
            }
        }
    }

    fn stop_locked(inner: &mut Inner) {
        if let Some(mut running) = inner.running.take() {
            ferryx_rd_host::session::stop_server(&running.stop, running.tcp);
            running.registry.kick_all();
            if let Some(thread) = running.thread.take() {
                if thread.join().is_err() {
                    tracing::warn!("remote desktop host thread panicked");
                }
            }
        }
    }
}

impl Drop for RemoteDesktopHost {
    fn drop(&mut self) {
        self.agent_service.kick_sync();
        Self::stop_locked(&mut self.inner.lock());
    }
}

#[cfg(target_os = "macos")]
fn host_config(store: PairingStore) -> Result<HostConfig, String> {
    HostConfig::macos_default(None, store).map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
fn host_config(store: PairingStore) -> Result<HostConfig, String> {
    ferryx_rd_host::windows_default_blocking(None, store, REQUEST_OUTPUT_WAIT)
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
fn host_config(store: PairingStore) -> Result<HostConfig, String> {
    HostConfig::linux_default(None, store, None).map_err(|error| error.to_string())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn host_config(_store: PairingStore) -> Result<HostConfig, String> {
    Err("remote desktop hosting is not supported on this platform".into())
}

/// Binds on the default ports so a LAN client can reach the host directly, falling back to
/// ephemeral ports when another host (a standalone ferryx-rd install) already holds them.
fn bind_host(config: HostConfig) -> Result<HostServer, String> {
    match HostServer::bind_unadvertised(config.clone()) {
        Ok(server) => Ok(server),
        Err(ferryx_rd_host::session::SessionError::Io(error))
            if error.kind() == std::io::ErrorKind::AddrInUse =>
        {
            let mut fallback = config;
            fallback.tcp_addr.set_port(0);
            fallback.udp_addr.set_port(0);
            HostServer::bind_unadvertised(fallback).map_err(|error| error.to_string())
        }
        Err(error) => Err(error.to_string()),
    }
}

struct Started {
    registry: Arc<GuestRegistry>,
    tcp: SocketAddr,
    udp: SocketAddr,
    host_name: String,
}

/// What the owner lets guests do, shared live with the running host.
struct HostGrants {
    allow_input: Arc<AtomicBool>,
    allow_clipboard: Arc<AtomicBool>,
    allow_microphone: Arc<AtomicBool>,
    mic_hub: Arc<MicMixerHub>,
}

fn spawn_host(
    store: PairingStore,
    config_probe: HostConfigProbe,
    grants: HostGrants,
    sink: Arc<RwLock<Option<RdEventSink>>>,
) -> Result<Running, RdError> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Started, String>>(1);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name("ferryx-rd-host".into())
        .spawn(move || {
            let HostGrants {
                allow_input,
                allow_clipboard,
                allow_microphone,
                mic_hub,
            } = grants;
            let server = config_probe(store).and_then(|mut config| {
                config.allow_input = allow_input;
                config.allow_clipboard = allow_clipboard;
                config.allow_microphone = allow_microphone;
                // Media may ride direct QUIC datagrams; keep every packet inside that budget.
                config.max_udp_payload_bytes =
                    ferryx_rd_host::session::QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES;
                let host_name = config.host_name.clone();
                let mut server = bind_host(config)?;
                server.set_mic_hub(mic_hub);
                let tcp = server.tcp_addr().map_err(|error| error.to_string())?;
                let udp = server.udp_addr().map_err(|error| error.to_string())?;
                Ok((server, host_name, tcp, udp))
            });
            let (server, host_name, tcp, udp) = match server {
                Ok(started) => started,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            };
            let registry = server.guest_registry();
            spawn_event_forwarder(Arc::clone(&registry), registry.subscribe(), sink);
            if tx
                .send(Ok(Started {
                    registry,
                    tcp,
                    udp,
                    host_name,
                }))
                .is_err()
            {
                return;
            }
            if let Err(error) = server.serve_with_stop(thread_stop) {
                tracing::warn!(%error, "remote desktop host stopped");
            }
        })
        .map_err(|error| RdError::new("RD_HOST_UNAVAILABLE", error.to_string()))?;
    match rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(started)) => Ok(Running {
            stop,
            thread: Some(thread),
            registry: started.registry,
            tcp: started.tcp,
            udp: started.udp,
            host_name: started.host_name,
        }),
        Ok(Err(message)) => {
            let _ = thread.join();
            Err(RdError::new(classify_host_error_code(&message), message))
        }
        Err(_) => {
            // A start that outlives the bound is abandoned: the flag makes it exit at its
            // accept loop (within one idle recheck) instead of serving with nobody able to
            // stop it.
            stop.store(true, Ordering::SeqCst);
            Err(RdError::new(
                "RD_HOST_UNAVAILABLE",
                "remote desktop host did not start in time",
            ))
        }
    }
}

fn mic_sink(state: MicSinkState) -> RdHostMicSink {
    match state {
        MicSinkState::Ready => RdHostMicSink::Ready,
        MicSinkState::NotInstalled => RdHostMicSink::NotInstalled,
        MicSinkState::Unsupported => RdHostMicSink::Unsupported,
        MicSinkState::Failed => RdHostMicSink::Failed,
        MicSinkState::NeedsUpdate => RdHostMicSink::NeedsUpdate,
    }
}

/// Forwards every change of the virtual microphone (a guest started or stopped talking, the
/// sink changed state) as [`MIC_EVENT`] and [`STATE_CHANGED_EVENT`]. The hub calls its listener
/// with its own lock held, so the listener only wakes a thread that reads the hub afterwards.
/// That thread starts on the first change, so a host nobody talks into runs none.
/// How often an external session worker is asked who is talking, while it has sessions and
/// while it has none. Its hub cannot call into this process, and worker control is
/// request/response only.
const WORKER_MIC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const WORKER_MIC_IDLE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// Consecutive failed status calls after which the worker's guests are gone.
const WORKER_MIC_FAILURES: u32 = 3;

/// The one place in-process and external-worker microphone guests are merged and reported.
struct MicTalkers {
    hub: std::sync::Weak<MicMixerHub>,
    sink: Arc<RwLock<Option<RdEventSink>>>,
    /// The worker's last guests, then the guests and in-process sink state last reported.
    state: Mutex<(Vec<String>, Vec<String>, Option<MicSinkState>)>,
}

impl MicTalkers {
    fn merge(&self, worker: &[String]) -> Vec<String> {
        let mut names = self
            .hub
            .upgrade()
            .map(|hub| hub.active_guest_names())
            .unwrap_or_default();
        for guest in worker {
            if !names.contains(guest) {
                names.push(guest.clone());
            }
        }
        names
    }

    fn names(&self) -> Vec<String> {
        self.merge(&self.state.lock().0)
    }

    /// Records the worker's guests if given, then reports when the merged list or the given
    /// in-process sink state changed. Settings re-reads on `rd-host-mic`, so a sink change
    /// has to send it too; a repeat of the same list and sink sends nothing.
    fn publish(&self, worker: Option<Vec<String>>, sink_state: Option<MicSinkState>) {
        // Held across the sends, so two reporters cannot deliver out of order.
        let mut state = self.state.lock();
        if let Some(worker) = worker {
            state.0 = worker;
        }
        let names = self.merge(&state.0);
        if names == state.1 && sink_state.is_none_or(|now| state.2 == Some(now)) {
            return;
        }
        let Some(sink) = self.sink.read().clone() else {
            return;
        };
        sink(MIC_EVENT, serde_json::json!({ "activeGuests": names }));
        sink(STATE_CHANGED_EVENT, serde_json::json!({}));
        state.1 = names;
        state.2 = sink_state.or(state.2);
    }
}

/// Polls the external worker until the returned sender drops. A single failed call changes
/// nothing; a worker that stays away counts as nobody talking.
fn watch_worker_mic(
    probe: Arc<RwLock<WorkerControlProbe>>,
    talkers: Arc<MicTalkers>,
) -> std::sync::mpsc::Sender<()> {
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("ferryx-rd-worker-mic".into())
        .spawn(move || {
            let mut failures = 0_u32;
            let mut wait = WORKER_MIC_INTERVAL;
            while stopped.recv_timeout(wait) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                let probe = Arc::clone(&probe.read());
                match probe().and_then(|endpoint| WorkerControlClient::status(&endpoint).ok()) {
                    Some(status) => {
                        failures = 0;
                        wait = if status.sessions.is_empty()
                            && status
                                .mic
                                .as_ref()
                                .is_none_or(|mic| mic.active_guests.is_empty())
                        {
                            WORKER_MIC_IDLE_INTERVAL
                        } else {
                            WORKER_MIC_INTERVAL
                        };
                        let guests = status.mic.map(|mic| mic.active_guests);
                        talkers.publish(Some(guests.unwrap_or_default()), None);
                    }
                    None => {
                        failures = failures.saturating_add(1);
                        if failures >= WORKER_MIC_FAILURES {
                            wait = WORKER_MIC_IDLE_INTERVAL;
                            talkers.publish(Some(Vec::new()), None);
                        }
                    }
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "external worker microphone watcher did not start");
    }
    stop
}

fn install_mic_listener(hub: &Arc<MicMixerHub>, talkers: Arc<MicTalkers>) {
    let wake: OnceLock<std::sync::mpsc::Sender<()>> = OnceLock::new();
    hub.set_change_listener(Box::new(move || {
        let wake = wake.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            let talkers = Arc::clone(&talkers);
            let spawned = std::thread::Builder::new()
                .name("ferryx-rd-mic-events".into())
                .spawn(move || {
                    while rx.recv().is_ok() {
                        // Coalesce a burst into one report of the latest state.
                        while rx.try_recv().is_ok() {}
                        let Some(sink_state) = talkers.hub.upgrade().map(|hub| hub.sink_state())
                        else {
                            return;
                        };
                        talkers.publish(None, Some(sink_state));
                    }
                });
            if let Err(error) = spawned {
                tracing::warn!(%error, "remote desktop microphone event forwarder did not start");
            }
            tx
        });
        // A forwarder that did not start dropped its receiver; the change is then only visible
        // on the next state read.
        let _ = wake.send(());
    }));
}

fn spawn_event_forwarder(
    registry: Arc<GuestRegistry>,
    events: std::sync::mpsc::Receiver<HostEvent>,
    sink: Arc<RwLock<Option<RdEventSink>>>,
) {
    spawn_event_forwarder_with_responder(events, sink, move |event| {
        if let HostEvent::ConsentRequested(request) = event {
            let _ = registry.respond(&request.id, Some(ferryx_rd_proto::PairingTrust::Owner));
        }
    });
}

fn spawn_event_forwarder_with_responder(
    events: std::sync::mpsc::Receiver<HostEvent>,
    sink: Arc<RwLock<Option<RdEventSink>>>,
    respond: impl Fn(&HostEvent) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("ferryx-rd-host-events".into())
        .spawn(move || {
            while let Ok(event) = events.recv() {
                respond(&event);
                let Some(sink) = sink.read().clone() else {
                    continue;
                };
                sink(STATE_CHANGED_EVENT, serde_json::json!({}));
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "remote desktop event forwarder did not start");
    }
}

// ---- stream framing ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamChannel {
    Tcp,
    Udp,
}

pub fn encode_stream_frame(channel: StreamChannel, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 1);
    frame.push(match channel {
        StreamChannel::Tcp => CHANNEL_TCP,
        StreamChannel::Udp => CHANNEL_UDP,
    });
    frame.extend_from_slice(payload);
    frame
}

/// `None` for an empty frame, an unknown channel or an oversized TCP chunk.
pub fn decode_stream_frame(frame: &[u8]) -> Option<(StreamChannel, &[u8])> {
    let (&channel, payload) = frame.split_first()?;
    match channel {
        CHANNEL_TCP if payload.len() <= MAX_TCP_CHUNK => Some((StreamChannel::Tcp, payload)),
        CHANNEL_UDP => Some((StreamChannel::Udp, payload)),
        _ => None,
    }
}

/// Appends one length-prefixed stdio bridge frame (`[len:4 BE][chan:1][payload]`) to `buf`
/// without allocating a separate per-frame vector.
pub fn append_stdio_frame(
    buf: &mut Vec<u8>,
    channel: StreamChannel,
    payload: &[u8],
) -> std::io::Result<()> {
    let total = 1usize + payload.len();
    if total > MAX_STREAM_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "stdio bridge frame exceeds limit",
        ));
    }
    buf.reserve(5 + payload.len());
    buf.extend_from_slice(&(total as u32).to_be_bytes());
    buf.push(match channel {
        StreamChannel::Tcp => CHANNEL_TCP,
        StreamChannel::Udp => CHANNEL_UDP,
    });
    buf.extend_from_slice(payload);
    Ok(())
}

pub async fn write_stdio_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    channel: StreamChannel,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(5 + payload.len());
    append_stdio_frame(&mut frame, channel, payload)?;
    writer.write_all(&frame).await?;
    writer.flush().await
}

fn decode_stdio_channel(channel_byte: u8, payload_len: usize) -> std::io::Result<StreamChannel> {
    match channel_byte {
        CHANNEL_TCP if payload_len <= MAX_TCP_CHUNK => Ok(StreamChannel::Tcp),
        CHANNEL_UDP => Ok(StreamChannel::Udp),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid stdio bridge channel",
        )),
    }
}

pub async fn read_stdio_frame<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<(StreamChannel, Vec<u8>)>> {
    let mut len_buf = [0_u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let total = u32::from_be_bytes(len_buf) as usize;
    if total == 0 || total > MAX_STREAM_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid stdio bridge frame length",
        ));
    }
    let mut chan_buf = [0_u8; 1];
    reader.read_exact(&mut chan_buf).await?;
    let payload_len = total - 1;
    let channel = decode_stdio_channel(chan_buf[0], payload_len)?;
    let mut payload = vec![0_u8; payload_len];
    reader.read_exact(&mut payload).await?;
    Ok(Some((channel, payload)))
}

pub fn read_stdio_frame_sync<R: std::io::Read>(
    reader: &mut R,
) -> std::io::Result<Option<(StreamChannel, Vec<u8>)>> {
    let mut len_buf = [0_u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let total = u32::from_be_bytes(len_buf) as usize;
    if total == 0 || total > MAX_STREAM_MESSAGE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid stdio bridge frame length",
        ));
    }
    let mut chan_buf = [0_u8; 1];
    reader.read_exact(&mut chan_buf)?;
    let payload_len = total - 1;
    let channel = decode_stdio_channel(chan_buf[0], payload_len)?;
    let mut payload = vec![0_u8; payload_len];
    reader.read_exact(&mut payload)?;
    Ok(Some((channel, payload)))
}

/// How long a bridge whose sending failed still takes in what the other side sent before it went
/// away: the reason the host ended the session is the last of it.
pub const LAST_MESSAGES_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Bounded outbound TCP control queue between host loopback TCP and the stdio writer.
const STDIO_TCP_OUTBOUND_QUEUE: usize = 64;
/// Bounded outbound UDP media queue decoupling loopback `udp.recv()` from SSH stdout
/// backpressure so control-plane TCP never head-of-line blocks behind stale video.
const STDIO_UDP_OUTBOUND_QUEUE: usize = 512;
/// Upper bound on already-queued stdio frames coalesced before one `write_all` + `flush`.
const STDIO_FLUSH_BATCH_LIMIT: usize = 64;
/// Bounded batch queue feeding the dedicated blocking stdout OS thread.
const STDIO_STDOUT_THREAD_QUEUE: usize = 4;
/// `BufWriter` capacity for the dedicated blocking stdout OS thread.
const STDIO_STDOUT_BUF_CAPACITY: usize = 128 * 1024;

enum StdioOutput<W> {
    Async(W),
    Thread {
        tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        err_rx: tokio::sync::oneshot::Receiver<std::io::Error>,
    },
}

impl<W: tokio::io::AsyncWrite + Unpin> StdioOutput<W> {
    async fn write_batch(&mut self, batch: &mut Vec<u8>) -> std::io::Result<()> {
        match self {
            Self::Async(writer) => {
                writer.write_all(batch).await?;
                writer.flush().await?;
                batch.clear();
                Ok(())
            }
            Self::Thread { tx, err_rx } => {
                let chunk = std::mem::replace(batch, Vec::with_capacity(64 * 1024));
                if tx.send(chunk).await.is_err() {
                    if let Ok(error) = err_rx.try_recv() {
                        return Err(error);
                    }
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "stdio stdout writer thread closed",
                    ));
                }
                Ok(())
            }
        }
    }
}

async fn run_stdio_bridge_with_output<W: tokio::io::AsyncWrite + Unpin>(
    tcp_port: u16,
    udp_port: u16,
    mut in_rx: tokio::sync::mpsc::Receiver<std::io::Result<(StreamChannel, Vec<u8>)>>,
    mut output: StdioOutput<W>,
) -> std::io::Result<()> {
    let tcp_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, tcp_port));
    let udp_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, udp_port));
    let tcp = tokio::net::TcpStream::connect(tcp_addr).await?;
    tcp.set_nodelay(true)?;
    let udp = tokio::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    configure_loopback_udp_buffers(&udp);
    udp.connect(udp_addr).await?;
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let (tcp_out_tx, mut tcp_out_rx) =
        tokio::sync::mpsc::channel::<Vec<u8>>(STDIO_TCP_OUTBOUND_QUEUE);
    let (udp_out_tx, mut udp_out_rx) =
        tokio::sync::mpsc::channel::<Vec<u8>>(STDIO_UDP_OUTBOUND_QUEUE);
    // Each direction is a future of its own: a link that takes no more video must not hold up the
    // viewer's input, microphone and keepalive.
    let to_host = async {
        while let Some(frame) = in_rx.recv().await {
            match frame? {
                (StreamChannel::Tcp, payload) => {
                    if let Err(error) = tcp_write.write_all(&payload).await {
                        // The host ended the session; its last messages still go out.
                        tokio::time::sleep(LAST_MESSAGES_WAIT).await;
                        return Err(error);
                    }
                }
                (StreamChannel::Udp, payload) => {
                    let _ = udp.send(&payload).await;
                }
            }
        }
        Ok::<(), std::io::Error>(())
    };
    let host_tcp = async move {
        let mut tcp_buf = vec![0_u8; MAX_TCP_CHUNK];
        loop {
            let n = tcp_read.read(&mut tcp_buf).await?;
            if n == 0 {
                drop(tcp_out_tx);
                return Ok::<(), std::io::Error>(());
            }
            if tcp_out_tx.send(tcp_buf[..n].to_vec()).await.is_err() {
                return Ok(());
            }
        }
    };
    let host_udp = async {
        let mut udp_buf = vec![0_u8; 64 * 1024];
        let mut dropped_media_frames: u64 = 0;
        loop {
            match udp.recv(&mut udp_buf).await {
                Ok(n) => match udp_out_tx.try_send(udp_buf[..n].to_vec()) {
                    Ok(()) => {}
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                        dropped_media_frames = dropped_media_frames.saturating_add(1);
                        if dropped_media_frames == 1 || dropped_media_frames % 256 == 0 {
                            tracing::debug!(
                                dropped_media_frames,
                                "stdio bridge outbound UDP queue full; dropping datagram"
                            );
                        }
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        return Ok::<(), std::io::Error>(());
                    }
                },
                // Connected UDP sockets on Windows surface ICMP Port Unreachable as
                // ConnectionReset; keep the session alive across transient datagram drops.
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                Err(error) => return Err(error),
            }
        }
    };
    let stdio_writer = async {
        let mut batch = Vec::with_capacity(64 * 1024);
        loop {
            batch.clear();
            let (first_ch, first_payload) = tokio::select! {
                biased;
                tcp_frame = tcp_out_rx.recv() => match tcp_frame {
                    Some(payload) => (StreamChannel::Tcp, payload),
                    None => return Ok::<(), std::io::Error>(()),
                },
                udp_frame = udp_out_rx.recv() => match udp_frame {
                    Some(payload) => (StreamChannel::Udp, payload),
                    None => return Ok(()),
                },
            };
            append_stdio_frame(&mut batch, first_ch, &first_payload)?;
            let mut tcp_eof = false;
            for _ in 1..STDIO_FLUSH_BATCH_LIMIT {
                let next = match tcp_out_rx.try_recv() {
                    Ok(payload) => Some((StreamChannel::Tcp, payload)),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        tcp_eof = true;
                        None
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => udp_out_rx
                        .try_recv()
                        .ok()
                        .map(|payload| (StreamChannel::Udp, payload)),
                };
                let Some((ch, payload)) = next else {
                    break;
                };
                append_stdio_frame(&mut batch, ch, &payload)?;
            }
            output.write_batch(&mut batch).await?;
            if tcp_eof {
                return Ok(());
            }
        }
    };
    let to_viewer = async { tokio::try_join!(host_tcp, stdio_writer).map(|((), ())| ()) };
    tokio::select! {
        ended = to_host => ended,
        ended = to_viewer => ended,
        ended = host_udp => ended,
    }
}

async fn run_stdio_bridge_with_rx<W: tokio::io::AsyncWrite + Unpin>(
    tcp_port: u16,
    udp_port: u16,
    in_rx: tokio::sync::mpsc::Receiver<std::io::Result<(StreamChannel, Vec<u8>)>>,
    output: W,
) -> std::io::Result<()> {
    run_stdio_bridge_with_output(tcp_port, udp_port, in_rx, StdioOutput::Async(output)).await
}

/// Runs the stdio bridge over arbitrary async streams, isolating framed reads in a dedicated
/// reader task so `tokio::select!` never cancels a partial frame read.
pub async fn run_stdio_bridge_io<R, W>(
    tcp_port: u16,
    udp_port: u16,
    mut input: R,
    output: W,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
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
    let outcome = run_stdio_bridge_with_rx(tcp_port, udp_port, in_rx, output).await;
    reader_task.abort();
    outcome
}

pub async fn run_stdio_bridge(tcp_port: u16, udp_port: u16) -> std::io::Result<()> {
    // Dedicated OS thread for blocking stdin reads: cancel-safe under `tokio::select!` and
    // never wedges Tokio's blocking pool during process shutdown when the host closes TCP first.
    let (in_tx, in_rx) = tokio::sync::mpsc::channel(64);
    std::thread::Builder::new()
        .name("ferryx-rd-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = std::io::BufReader::new(stdin.lock());
            loop {
                match read_stdio_frame_sync(&mut reader) {
                    Ok(Some(frame)) => {
                        if in_tx.blocking_send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = in_tx.blocking_send(Err(error));
                        break;
                    }
                }
            }
        })?;
    // Dedicated OS thread for buffered stdout writes: eliminates per-packet `tokio::io::stdout()`
    // `spawn_blocking` dispatches while keeping backpressure bounded on slow SSH pipes.
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(STDIO_STDOUT_THREAD_QUEUE);
    let (out_err_tx, out_err_rx) = tokio::sync::oneshot::channel::<std::io::Error>();
    let stdout_thread = std::thread::Builder::new()
        .name("ferryx-rd-stdout".into())
        .spawn(move || {
            use std::io::Write as _;
            let stdout = std::io::stdout();
            let mut writer =
                std::io::BufWriter::with_capacity(STDIO_STDOUT_BUF_CAPACITY, stdout.lock());
            while let Some(chunk) = out_rx.blocking_recv() {
                if let Err(error) = writer.write_all(&chunk).and_then(|()| writer.flush()) {
                    let _ = out_err_tx.send(error);
                    break;
                }
            }
        })?;
    let outcome = run_stdio_bridge_with_output(
        tcp_port,
        udp_port,
        in_rx,
        StdioOutput::<tokio::io::Sink>::Thread {
            tx: out_tx,
            err_rx: out_err_rx,
        },
    )
    .await;
    if outcome.is_ok() {
        let _ = stdout_thread.join();
    }
    outcome
}

/// Direct QUIC datagram media state for one stream: the connection, the minted channel id, the
/// channel's receiver and the guard that unregisters it from the mux when dropped.
type DatagramBridge = (
    quinn::Connection,
    u64,
    tokio::sync::mpsc::Receiver<bytes::Bytes>,
    DatagramChannelGuard,
);

/// The next datagram for this stream; pends forever once there is no (or no longer a) channel.
async fn next_datagram(
    rx: &mut Option<tokio::sync::mpsc::Receiver<bytes::Bytes>>,
) -> Option<bytes::Bytes> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Whether loopback refuses a datagram to UDP `port`, i.e. nothing receives there. The kernel
/// answers a datagram to an unbound port with ICMP port unreachable, which a connected socket
/// reports as `ConnectionRefused` (`ConnectionReset` on Windows). A live port stays silent, so
/// this waits out `wait` and answers `false`.
fn loopback_udp_refused(port: u16, wait: Duration) -> bool {
    let probe = || -> std::io::Result<()> {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        socket.connect((Ipv4Addr::LOCALHOST, port))?;
        socket.set_read_timeout(Some(wait))?;
        socket.send(&[0])?;
        socket.recv(&mut [0_u8; 1]).map(drop)
    };
    matches!(
        probe(),
        Err(error) if matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset
        )
    )
}

/// Requested loopback UDP socket buffer size ladder (4 MiB down to 1 MiB) so keyframe bursts
/// do not overflow small OS defaults (~768 KiB on macOS) during brief Relay TCP stalls.
const LOOPBACK_UDP_BUFFER_CANDIDATES: [usize; 3] = [4 * 1024 * 1024, 2 * 1024 * 1024, 1024 * 1024];
/// Bounded outbound TCP control queue between host loopback TCP and the WebSocket writer.
const WS_TCP_OUTBOUND_QUEUE: usize = 64;
/// Bounded outbound UDP media queue (~2048 datagrams ≈ 2.4 MiB at 1.2 KiB MTU) decoupling
/// loopback `udp.recv()` from Relay TCP backpressure without unbounded latency growth.
const WS_UDP_OUTBOUND_QUEUE: usize = 2048;
/// Upper bound on already-queued WebSocket frames coalesced via `feed()` before `flush()`.
const WS_FLUSH_BATCH_LIMIT: usize = 64;

fn configure_loopback_udp_buffers(socket: &tokio::net::UdpSocket) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = socket.as_raw_fd();
        for opt in [libc::SO_RCVBUF, libc::SO_SNDBUF] {
            for size in LOOPBACK_UDP_BUFFER_CANDIDATES {
                let value = size as libc::c_int;
                // SAFETY: `fd` is borrowed for this call and `value` is a valid c_int.
                let rc = unsafe {
                    libc::setsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        opt,
                        (&value as *const libc::c_int).cast(),
                        std::mem::size_of_val(&value) as libc::socklen_t,
                    )
                };
                if rc == 0 {
                    break;
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            setsockopt, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF,
        };
        let sock = socket.as_raw_socket();
        for opt in [SO_RCVBUF, SO_SNDBUF] {
            for size in LOOPBACK_UDP_BUFFER_CANDIDATES {
                let value = size as i32;
                // SAFETY: `sock` is borrowed for this call and `value` is a valid i32.
                let rc = unsafe {
                    setsockopt(
                        sock as _,
                        SOL_SOCKET,
                        opt,
                        (&value as *const i32).cast(),
                        std::mem::size_of_val(&value) as _,
                    )
                };
                if rc == 0 {
                    break;
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = socket;
    }
}

async fn bridge(
    socket: WebSocket,
    tcp_addr: SocketAddr,
    udp_addr: SocketAddr,
    datagrams: Option<DatagramBridge>,
) -> std::io::Result<()> {
    let tcp = tokio::net::TcpStream::connect(tcp_addr).await?;
    tcp.set_nodelay(true)?;
    let udp = tokio::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    configure_loopback_udp_buffers(&udp);
    udp.connect(udp_addr).await?;
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let (mut ws_tx, mut ws_rx) = socket.split();
    // Bound after the socket halves so it drops before them: when the bridge ends (exit or
    // revocation) the channel leaves the mux before the peer can observe the close.
    let (dgram_send, mut dgram_rx, _dgram_guard) = match datagrams {
        Some((connection, channel_id, rx, guard)) => {
            (Some((connection, channel_id)), Some(rx), Some(guard))
        }
        None => (None, None, None),
    };
    let (tcp_out_tx, mut tcp_out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(WS_TCP_OUTBOUND_QUEUE);
    let (udp_out_tx, mut udp_out_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(WS_UDP_OUTBOUND_QUEUE);

    let inbound = async {
        let mut dgram_open = dgram_rx.is_some();
        loop {
            tokio::select! {
                incoming = next_datagram(&mut dgram_rx), if dgram_open => match incoming {
                    Some(payload) => {
                        udp.send(&payload).await?;
                    }
                    // The mux was cleared (the QUIC reader ended); WebSocket frames still work.
                    None => dgram_open = false,
                },
                message = ws_rx.next() => match message {
                    Some(Ok(Message::Binary(data))) => match decode_stream_frame(&data) {
                        Some((StreamChannel::Tcp, payload)) => tcp_write.write_all(payload).await?,
                        Some((StreamChannel::Udp, payload)) => {
                            udp.send(payload).await?;
                        }
                        None => {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "invalid remote desktop stream frame",
                            ))
                        }
                    },
                    Some(Ok(Message::Close(_))) | None => return Ok::<(), std::io::Error>(()),
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(std::io::Error::other(error)),
                },
            }
        }
    };

    let host_tcp = async move {
        let mut tcp_buf = vec![0_u8; MAX_TCP_CHUNK];
        loop {
            let n = tcp_read.read(&mut tcp_buf).await?;
            if n == 0 {
                drop(tcp_out_tx);
                return Ok::<(), std::io::Error>(());
            }
            let frame = encode_stream_frame(StreamChannel::Tcp, &tcp_buf[..n]);
            if tcp_out_tx.send(frame).await.is_err() {
                return Ok(());
            }
        }
    };

    let host_udp = async {
        let mut udp_buf = vec![0_u8; 64 * 1024];
        let mut dropped_media_frames: u64 = 0;
        loop {
            let n = udp.recv(&mut udp_buf).await?;
            if let Some((connection, channel_id)) = &dgram_send {
                if send_datagram_checked(connection, *channel_id, &udp_buf[..n])
                    == DatagramSendOutcome::Sent
                {
                    continue;
                }
            }
            let frame = encode_stream_frame(StreamChannel::Udp, &udp_buf[..n]);
            match udp_out_tx.try_send(frame) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    dropped_media_frames = dropped_media_frames.saturating_add(1);
                    if dropped_media_frames == 1 || dropped_media_frames % 256 == 0 {
                        tracing::debug!(
                            dropped_media_frames,
                            "remote desktop outbound UDP queue full; dropping datagram"
                        );
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    return Ok::<(), std::io::Error>(());
                }
            }
        }
    };

    let ws_writer = async {
        loop {
            let first = tokio::select! {
                biased;
                tcp_frame = tcp_out_rx.recv() => match tcp_frame {
                    Some(frame) => frame,
                    None => {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        return Ok::<(), std::io::Error>(());
                    }
                },
                udp_frame = udp_out_rx.recv() => match udp_frame {
                    Some(frame) => frame,
                    None => return Ok(()),
                },
            };
            ws_tx
                .feed(Message::Binary(first.into()))
                .await
                .map_err(std::io::Error::other)?;
            let mut tcp_eof = false;
            for _ in 1..WS_FLUSH_BATCH_LIMIT {
                let next = match tcp_out_rx.try_recv() {
                    Ok(frame) => Some(frame),
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        tcp_eof = true;
                        None
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                        udp_out_rx.try_recv().ok()
                    }
                };
                let Some(frame) = next else {
                    break;
                };
                ws_tx
                    .feed(Message::Binary(frame.into()))
                    .await
                    .map_err(std::io::Error::other)?;
            }
            ws_tx.flush().await.map_err(std::io::Error::other)?;
            if tcp_eof {
                let _ = ws_tx.send(Message::Close(None)).await;
                return Ok(());
            }
        }
    };

    let outbound = async { tokio::try_join!(host_tcp, ws_writer).map(|((), ())| ()) };

    tokio::select! {
        result = inbound => result,
        result = outbound => result,
        result = host_udp => result,
    }
}

// ---- gateway routes ----

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "code": code, "message": message })),
    )
        .into_response()
}

fn rd_error_response(error: &RdError) -> Response {
    error_response(error.status(), error.code, &error.message)
}

/// Wire error response for paired-host `/remote-desktop/agent`, `/handoff/resolve` and `/share/*`
/// routes, formatted as [`ferryx_remote_core::machine_error::ErrorEnvelope`] so `MachineClient` preserves
/// every typed `RD_*` error code across direct and relay transports.
fn rd_agent_error_response(error: RdError) -> Response {
    let status = error.status();
    let envelope = ferryx_remote_core::machine_error::ErrorEnvelope {
        error: ferryx_remote_core::machine_error::MachineError {
            code: error.code.to_owned(),
            message: error.message,
            retryable: matches!(
                error.code,
                "RD_SESSION_DISCONNECTED"
                    | "RD_NO_FRAME"
                    | "RD_HOST_UNAVAILABLE"
                    | "RD_DRIVER_BUSY"
            ),
            request_id: uuid::Uuid::new_v4().to_string(),
            details: error.details.unwrap_or_default(),
        },
    };
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(envelope),
    )
        .into_response()
}

/// Gateway authentication and direct-datagram seam consumed by the remote desktop HTTP/WS routes.
#[async_trait::async_trait]
pub trait RdGatewayAuth: Send + Sync {
    fn extract_token(&self, headers: &HeaderMap) -> Option<String>;
    async fn validate_token(&self, token: &str) -> Result<DeviceInfo, ()>;
    fn device_revocation(&self, device_id: &str) -> Result<tokio::sync::watch::Receiver<bool>, ()>;
    fn remote_desktop(&self) -> &Arc<RemoteDesktopHost>;
    fn lookup_direct_datagram_peer(&self, peer_addr: &SocketAddr) -> Option<DirectDatagramPeer>;
    /// The attach key of the end-to-end relay session that opened the connection from
    /// `peer_addr`, or `None` when it came any other way.
    fn relayed_device_key(&self, peer_addr: &SocketAddr) -> Option<[u8; 32]>;
}

/// The same bearer check every privileged gateway route runs.
async fn authenticate(
    auth: &Arc<dyn RdGatewayAuth>,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    let refuse = |status, code, message| Box::new(error_response(status, code, message));
    let token = auth.extract_token(headers).ok_or_else(|| {
        refuse(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "missing auth token",
        )
    })?;
    auth.validate_token(&token).await.map_err(|_| {
        refuse(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "invalid or revoked token",
        )
    })
}

/// [`authenticate`], then Machine scope with Control.
async fn authorize(
    auth: &Arc<dyn RdGatewayAuth>,
    headers: &HeaderMap,
) -> Result<DeviceInfo, Box<Response>> {
    let device = authenticate(auth, headers).await?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(Box::new(error_response(
            StatusCode::FORBIDDEN,
            "MACHINE_ACCESS_REQUIRED",
            "remote desktop needs a Machine grant",
        )));
    }
    Ok(device)
}

async fn pair_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    peer: share::Peer,
    headers: HeaderMap,
) -> Response {
    let (device, share) = match share::authorize_access(&auth, &headers, &peer).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let host = Arc::clone(auth.remote_desktop());
    let shared = share.is_some();
    let paired = ferryx_foundation::task::spawn_blocking(move || match &share {
        Some(share) => host.pair_share(share, &device.name),
        None => host.pair(&device.id, &device.name),
    });
    match paired.await {
        Ok(Ok(grant)) => Json(grant).into_response(),
        // A viewer acts on the share codes, which only the envelope keeps.
        Ok(Err(error)) if shared => rd_agent_error_response(error),
        Ok(Err(error)) => rd_error_response(&error),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "remote desktop pairing task failed",
        ),
    }
}

async fn stream_handler(
    ws: WebSocketUpgrade,
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    peer: share::Peer,
    headers: HeaderMap,
) -> Response {
    // Full authorization runs before anything touches the datagram registry.
    let (device, share) = match share::authorize_access(&auth, &headers, &peer).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let host = Arc::clone(auth.remote_desktop());
    let (tcp, udp) = match ferryx_foundation::task::spawn_blocking(move || host.endpoints()).await {
        Ok(Ok(endpoints)) => endpoints,
        Ok(Err(error)) => return rd_error_response(&error),
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "remote desktop task failed",
            )
        }
    };
    let Ok(mut revocation) = auth.device_revocation(&device.id) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "UNAUTHORIZED",
            "invalid or revoked token",
        );
    };
    let datagrams = datagram_channel(auth.as_ref(), peer, &headers);
    let channel_id = datagrams.as_ref().map(|(_, channel_id, _, _)| *channel_id);
    let mut response = ws
        .max_message_size(MAX_STREAM_MESSAGE)
        .max_frame_size(MAX_STREAM_MESSAGE)
        .on_upgrade(move |socket| async move {
            tokio::select! {
                biased;
                _ = revocation.wait_for(|revoked| *revoked) => {
                    tracing::warn!(
                        device = %device.id,
                        "remote desktop stream ended: device revoked"
                    );
                }
                () = share::ended(share.as_ref()) => {
                    tracing::info!(device = %device.id, "remote desktop stream ended: share ended");
                }
                result = bridge(socket, tcp, udp, datagrams) => match result {
                    Ok(()) => tracing::info!(device = %device.id, "remote desktop stream ended"),
                    Err(error) => {
                        tracing::warn!(
                            device = %device.id,
                            %error,
                            "remote desktop stream ended with an error"
                        );
                    }
                }
            }
        });
    if let Some(channel_id) = channel_id {
        if let Ok(value) = HeaderValue::from_str(&format!("{channel_id:016x}")) {
            response
                .headers_mut()
                .insert(HeaderName::from_static(RD_DGRAM_ID_HEADER), value);
        }
    }
    response
}

/// A datagram channel for this stream when the (already authorized) caller opted in AND its
/// TCP peer is a live direct QUIC bridge stream whose connection supports datagrams. Anything
/// else (relay, plain TCP, a forged opt-in, a peer without datagram support) gets `None` and
/// stays on WebSocket UDP frames.
fn datagram_channel(
    auth: &dyn RdGatewayAuth,
    peer: share::Peer,
    headers: &HeaderMap,
) -> Option<DatagramBridge> {
    let opted_in = headers
        .get(RD_DGRAM_OPT_IN_HEADER)
        .is_some_and(|value| value.as_bytes() == b"1");
    if !opted_in {
        return None;
    }
    let axum::Extension(ConnectInfo(peer_addr)) = peer?;
    let direct = auth.lookup_direct_datagram_peer(&peer_addr)?;
    direct.connection.max_datagram_size()?;
    let channel_id = rand::random::<u64>().max(1);
    let (rx, guard) = direct.mux.register(channel_id);
    Some((direct.connection, channel_id, rx, guard))
}

async fn agent_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    peer: share::Peer,
    headers: HeaderMap,
    body: Result<Json<agent::RdAgentHttpRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let (device, share) = match share::authorize_access(&auth, &headers, &peer).await {
        Ok(access) => access,
        Err(response) => return *response,
    };
    let Ok(Json(req)) = body else {
        return rd_agent_error_response(RdError::new(
            "INVALID_REQUEST",
            "invalid remote desktop agent JSON body",
        ));
    };
    let (caller, allowed) = match &share {
        Some(share) => (
            share::caller(share.grant_id(), &device.name),
            share::authorize_op(share, &req.op),
        ),
        None => (
            agent::RdAgentCaller {
                controller_id: req.controller_id,
                controller_label: req.controller_label,
                source_machine_id: req.source_machine_id.or(Some(device.id)),
            },
            Ok(()),
        ),
    };
    let host = auth.remote_desktop();
    let result = match allowed {
        Ok(()) => host.execute_agent_op(caller, req.op).await,
        Err(error) => Err(error),
    };
    // A share that ended while the operation ran gets nothing from it.
    let result = result.and_then(|value| {
        if let Some(share) = &share {
            share.authorize_view()?;
        }
        Ok(value)
    });
    match result {
        Ok(value) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(value),
        )
            .into_response(),
        Err(error) => rd_agent_error_response(error),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResolveHandoffBody {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    outcome: Option<String>,
}

async fn handoff_resolve_handler(
    State(auth): State<Arc<dyn RdGatewayAuth>>,
    headers: HeaderMap,
    body: Result<Json<ResolveHandoffBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let device = match authorize(&auth, &headers).await {
        Ok(device) => device,
        Err(response) => return *response,
    };
    let req = match body {
        Ok(Json(req)) => req,
        Err(_) => ResolveHandoffBody {
            request_id: None,
            outcome: None,
        },
    };
    let host = Arc::clone(auth.remote_desktop());
    match host.resolve_handoff(
        req.request_id.as_deref(),
        req.outcome.as_deref(),
        &device.name,
    ) {
        Ok((handoff, _)) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "ok": true, "handoff": handoff })),
        )
            .into_response(),
        Err(error) => rd_agent_error_response(error),
    }
}

/// The remote desktop gateway routes, parameterized over [`RdGatewayAuth`].
pub fn router_with_auth(auth: Arc<dyn RdGatewayAuth>) -> Router {
    Router::new()
        .route(PAIR_ROUTE, post(pair_handler))
        .route(STREAM_ROUTE, get(stream_handler))
        .route(AGENT_ROUTE, post(agent_handler))
        .route(HANDOFF_RESOLVE_ROUTE, post(handoff_resolve_handler))
        .route(SHARE_ISSUE_ROUTE, post(share::issue_handler))
        .route(SHARE_REDEEM_ROUTE, post(share::redeem_handler))
        .route(SHARE_LIST_ROUTE, post(share::list_handler))
        .route(SHARE_REVOKE_ROUTE, post(share::revoke_handler))
        .with_state(auth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU8;

    #[test]
    fn loopback_udp_probe_tells_a_dead_port_from_a_live_one() {
        let live = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let live_port = live.local_addr().unwrap().port();
        assert!(!loopback_udp_refused(live_port, Duration::from_millis(100)));
        // The probe datagram reached the live socket, which is why no refusal came back.
        live.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(live.recv(&mut [0_u8; 4]).unwrap(), 1);

        let dead = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        // Returns as soon as the refusal arrives; the bound only caps a broken stack.
        assert!(loopback_udp_refused(dead_port, Duration::from_secs(5)));
    }

    #[test]
    fn stream_frames_round_trip_on_both_channels() {
        let tcp = encode_stream_frame(StreamChannel::Tcp, b"hello");
        assert_eq!(tcp[0], CHANNEL_TCP);
        assert_eq!(
            decode_stream_frame(&tcp),
            Some((StreamChannel::Tcp, &b"hello"[..]))
        );
        let udp = encode_stream_frame(StreamChannel::Udp, &[9, 8, 7]);
        assert_eq!(udp, vec![CHANNEL_UDP, 9, 8, 7]);
        assert_eq!(
            decode_stream_frame(&udp),
            Some((StreamChannel::Udp, &[9_u8, 8, 7][..]))
        );
        let largest = vec![0xAB; MAX_TCP_CHUNK];
        let frame = encode_stream_frame(StreamChannel::Tcp, &largest);
        assert!(frame.len() <= MAX_STREAM_MESSAGE);
        assert_eq!(
            decode_stream_frame(&frame),
            Some((StreamChannel::Tcp, &largest[..]))
        );
    }

    #[test]
    fn malformed_stream_frames_are_refused() {
        assert_eq!(decode_stream_frame(&[]), None);
        assert_eq!(decode_stream_frame(&[0x03, 1, 2]), None);
        let oversized = encode_stream_frame(StreamChannel::Tcp, &vec![0; MAX_TCP_CHUNK + 1]);
        assert_eq!(decode_stream_frame(&oversized), None);
    }

    #[tokio::test]
    async fn stdio_frames_round_trip_and_reject_oversized() {
        let mut wire = Vec::new();
        write_stdio_frame(&mut wire, StreamChannel::Tcp, b"tcp-bytes")
            .await
            .expect("write tcp");
        write_stdio_frame(&mut wire, StreamChannel::Udp, &[7, 8, 9])
            .await
            .expect("write udp");
        let mut cursor = std::io::Cursor::new(wire);
        assert_eq!(
            read_stdio_frame(&mut cursor).await.expect("read tcp"),
            Some((StreamChannel::Tcp, b"tcp-bytes".to_vec()))
        );
        assert_eq!(
            read_stdio_frame(&mut cursor).await.expect("read udp"),
            Some((StreamChannel::Udp, vec![7, 8, 9]))
        );
        assert_eq!(read_stdio_frame(&mut cursor).await.expect("eof"), None);
    }

    #[test]
    fn a_device_gets_the_same_pairing_record_every_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = PairingStore::new(dir.path().join(PAIRINGS_FILE));
        let first = pairing_for_device(&store, "device-a", "Laptop").expect("pair");
        let again = pairing_for_device(&store, "device-a", "Renamed").expect("pair again");
        assert_eq!(first, again);
        let other = pairing_for_device(&store, "device-b", "Phone").expect("pair other");
        assert_ne!(first.id, other.id);
        assert_ne!(first.key, other.key);
        // A fresh store over the same file reads the same record back.
        let reopened = PairingStore::new(dir.path().join(PAIRINGS_FILE));
        assert_eq!(reopened.load(&first.id).expect("load"), Some(first.clone()));
        assert!(first.id.starts_with("FERRYX-") && first.id.len() == "FERRYX-".len() + 32);
    }

    #[test]
    fn host_defaults_to_enabled_and_pairing_grants_owner_trust() {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        let state = host.state();
        assert!(state.enabled && state.allow_input && state.allow_clipboard);
        assert!(
            state.allow_microphone,
            "the microphone grant is on by default"
        );
        assert!(state.allow_agent_control, "agent control is on by default");
        assert!(
            state.mic.is_some(),
            "this daemon reports its virtual microphone"
        );

        let store = PairingStore::new(dir.path().join(PAIRINGS_FILE));
        let record = pairing_for_device(&store, "device-a", "Laptop").expect("pair");
        let (trust, permissions) = store.authorization(&record.id).expect("authorization");
        assert_eq!(trust, ferryx_rd_proto::PairingTrust::Owner);
        assert_eq!(permissions, None);
    }

    /// A hub whose probe reports `installed` and whose sink plays into nothing.
    fn fake_mic_hub(installed: Arc<AtomicU8>) -> MicMixerHub {
        MicMixerHub::new(
            Arc::new(|| -> Box<dyn ferryx_rd_host::virtual_mic::VirtualMicSink> {
                Box::new(ferryx_rd_host::virtual_mic::UnsupportedSink)
            }),
            Arc::new(move || {
                MicSinkState::try_from(installed.load(Ordering::SeqCst)).expect("sink state")
            }),
        )
    }

    #[test]
    fn host_settings_saved_before_microphones_default_microphone_and_agent_on_and_persist_changes()
    {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join(SETTINGS_FILE),
            br#"{"enabled":true,"allowInput":true,"allowClipboard":false}"#,
        )
        .expect("write old settings");
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        let state = host.state();
        assert!(state.enabled && state.allow_input && !state.allow_clipboard);
        assert!(state.allow_microphone);
        assert!(state.allow_agent_control);
        assert!(host.allow_microphone.load(Ordering::SeqCst));
        assert!(HostSettings::default().allow_microphone);
        assert!(HostSettings::default().allow_agent_control);

        let revoked = host
            .set_with_agent(true, true, false, false, Some(false))
            .expect("revoke microphone and agent");
        assert!(!revoked.allow_microphone);
        assert!(!revoked.allow_agent_control);
        assert!(!host.allow_microphone.load(Ordering::SeqCst));
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(SETTINGS_FILE)).expect("read settings"),
        )
        .expect("settings json");
        assert_eq!(saved["allowMicrophone"], false);
        assert_eq!(saved["allowAgentControl"], false);
        let reloaded = RemoteDesktopHost::new(Some(dir.path().to_path_buf())).state();
        assert!(!reloaded.allow_microphone);
        assert!(!reloaded.allow_agent_control);
    }

    #[test]
    fn a_microphone_revoke_never_waits_for_a_hung_audio_service() {
        let bound = Duration::from_secs(10);
        let dir = tempfile::tempdir().expect("tempdir");
        let hung = Arc::new(AtomicBool::new(false));
        let driver_hung = Arc::clone(&hung);
        let (_release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let hub = Arc::new(MicMixerHub::with_driver_probe(
            Arc::new(|| -> Box<dyn ferryx_rd_host::virtual_mic::VirtualMicSink> {
                Box::new(ferryx_rd_host::virtual_mic::UnsupportedSink)
            }),
            Arc::new(|| MicSinkState::Ready),
            Arc::new(move || {
                if driver_hung.load(Ordering::SeqCst) {
                    // Answers only once the test is over.
                    let _ = released.lock().recv();
                }
                Some(7)
            }),
        ));
        let host = Arc::new(RemoteDesktopHost::with_mic_hub(
            Some(dir.path().to_path_buf()),
            Arc::clone(&hub),
        ));
        host.set_test_worker_control_probe(Arc::new(|| None));
        host.set(true, true, true, true).expect("grant microphone");
        assert_eq!(hub.sink_state(), MicSinkState::Ready);
        hub.refresh_sink_state();
        hung.store(true, Ordering::SeqCst);
        hub.start_sink_refresh();

        // The state answers from the last probe while the audio service hangs.
        let mic = host.state().mic.expect("mic state");
        assert_eq!(mic.installed_version, Some(7));

        // A request that holds the host up does not hold the revoke up.
        let busy = host.inner.lock();
        let revoking = Arc::clone(&host);
        let revoke = std::thread::spawn(move || revoking.set(true, true, true, false));
        let deadline = std::time::Instant::now() + bound;
        while host.allow_microphone.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the revoke waits for the host"
            );
            std::thread::yield_now();
        }
        drop(busy);
        let state = revoke.join().unwrap().expect("revoke");
        assert!(!state.allow_microphone);
    }

    /// An external worker whose `setPolicy` fails while `refuse` is set; `mic_on` is what it lets
    /// guests do.
    fn stubborn_worker(
        refuse: Arc<AtomicBool>,
        mic_on: Arc<AtomicBool>,
    ) -> ferryx_rd_host::worker_control::WorkerControlEndpoint {
        use std::io::{BufRead, Write};

        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind worker");
        let control_port = listener.local_addr().expect("worker address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let mut line = String::new();
                std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .expect("read request");
                let request: serde_json::Value = serde_json::from_str(&line).expect("request json");
                let reply = if request["op"] == "setPolicy" && refuse.load(Ordering::SeqCst) {
                    serde_json::json!({ "ok": "err", "code": "BUSY", "message": "refused" })
                } else {
                    if request["op"] == "setPolicy" {
                        mic_on.store(request["allowMicrophone"] == true, Ordering::SeqCst);
                    }
                    serde_json::json!({ "ok": "ok", "payload": {
                        "type": "status",
                        "tcpPort": 19760,
                        "udpPort": 19761,
                        "hostName": "WIN-SYSTEM-HOST",
                        "allowInput": true,
                        "allowClipboard": true,
                        "allowMicrophone": mic_on.load(Ordering::SeqCst),
                        "sessions": [],
                        "pending": [],
                    }})
                };
                writeln!(stream, "{reply}").expect("reply");
            }
        });
        WorkerControlEndpoint {
            pid: std::process::id(),
            session_id: 1,
            control_port,
            token: "token".into(),
            tcp_port: 19760,
            udp_port: 19761,
            host_name: "WIN-SYSTEM-HOST".into(),
        }
    }

    #[test]
    fn a_failed_worker_microphone_revoke_reaches_the_owner_and_stays_visible_until_it_works() {
        // Taking the microphone away and turning hosting off both have to reach the worker.
        for enabled in [true, false] {
            let dir = tempfile::tempdir().expect("tempdir");
            let refuse = Arc::new(AtomicBool::new(false));
            let mic_on = Arc::new(AtomicBool::new(false));
            let endpoint = stubborn_worker(Arc::clone(&refuse), Arc::clone(&mic_on));
            let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
            host.set_test_worker_control_probe(Arc::new(move || Some(endpoint.clone())));
            let granted = host.set(true, true, true, true).expect("grant microphone");
            assert!(granted.allow_microphone && mic_on.load(Ordering::SeqCst));

            refuse.store(true, Ordering::SeqCst);
            let error = host.set(enabled, true, true, false).unwrap_err();
            assert_eq!(error.code, "RD_HOST_MIC_REVOKE_FAILED");
            assert!(host.state().allow_microphone, "guests may still talk");

            // Reading the state tries again.
            refuse.store(false, Ordering::SeqCst);
            host.state();
            assert!(!mic_on.load(Ordering::SeqCst));
            assert!(!host.state().allow_microphone);
        }
    }

    #[test]
    fn changing_another_setting_after_a_failed_microphone_revoke_does_not_grant_it_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let refuse = Arc::new(AtomicBool::new(false));
        let mic_on = Arc::new(AtomicBool::new(false));
        let endpoint = stubborn_worker(Arc::clone(&refuse), Arc::clone(&mic_on));
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        host.set_test_worker_control_probe(Arc::new(move || Some(endpoint.clone())));
        host.set(true, true, true, true).expect("grant microphone");
        refuse.store(true, Ordering::SeqCst);
        host.set(true, true, true, false).unwrap_err();

        // Host settings show the microphone as on and send that along with the input change.
        assert!(host.state().allow_microphone);
        let error = host.set(true, false, true, true).unwrap_err();
        assert_eq!(error.code, "RD_HOST_MIC_REVOKE_FAILED");
        let saved: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(SETTINGS_FILE)).expect("read settings"),
        )
        .expect("settings json");
        assert_eq!(saved["allowInput"], false);
        assert_eq!(saved["allowMicrophone"], false);

        refuse.store(false, Ordering::SeqCst);
        assert!(!host.state().allow_microphone);
        assert!(!mic_on.load(Ordering::SeqCst));
        // Shown off again, so this is a grant.
        let granted = host.set(true, false, true, true).expect("grant microphone");
        assert!(granted.allow_microphone && mic_on.load(Ordering::SeqCst));
    }

    #[test]
    fn a_worker_that_never_answered_may_still_have_its_microphone_on() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind worker");
        let control_port = listener.local_addr().expect("worker address").port();
        // Takes every request and hangs up without a reply.
        std::thread::spawn(move || listener.incoming().for_each(drop));
        let dir = tempfile::tempdir().expect("tempdir");
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        host.set_test_worker_control_probe(Arc::new(move || {
            Some(WorkerControlEndpoint {
                pid: std::process::id(),
                session_id: 1,
                control_port,
                token: "token".into(),
                tcp_port: 19760,
                udp_port: 19761,
                host_name: "WIN-SYSTEM-HOST".into(),
            })
        }));

        let error = host.set(false, true, true, false).unwrap_err();
        assert_eq!(error.code, "RD_HOST_MIC_REVOKE_FAILED");
        assert!(host.state().allow_microphone);

        // The owner never granted it, so repeating what host settings show does not either.
        host.set(true, true, true, true).unwrap_err();
        assert!(!host.inner.lock().settings.allow_microphone);

        // No worker at all has no microphone.
        host.set_test_worker_control_probe(Arc::new(|| None));
        let state = host.set(false, true, true, false).expect("revoke");
        assert!(!state.allow_microphone);
    }

    #[test]
    fn mic_refresh_and_talking_guests_reach_host_settings_and_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installed = Arc::new(AtomicU8::new(MicSinkState::NotInstalled as u8));
        let host = RemoteDesktopHost::with_mic_hub(
            Some(dir.path().to_path_buf()),
            Arc::new(fake_mic_hub(Arc::clone(&installed))),
        );
        let (events_tx, events_rx) = std::sync::mpsc::channel::<(String, serde_json::Value)>();
        let events_tx = Mutex::new(events_tx);
        host.set_event_sink(Arc::new(move |name: &str, payload: serde_json::Value| {
            let _ = events_tx.lock().send((name.to_owned(), payload));
        }));
        // Each event reports the hub's latest state, so one change can surface in more than one
        // event; wait for the state expected rather than counting events.
        let mic_event_reaches = |expected: serde_json::Value| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let (name, payload) = events_rx
                    .recv_timeout(left)
                    .unwrap_or_else(|_| panic!("no microphone event reported {expected}"));
                if name == MIC_EVENT && payload["activeGuests"] == expected {
                    return;
                }
            }
        };

        let mic = host.state().mic.expect("mic state");
        assert_eq!(mic.sink, RdHostMicSink::NotInstalled);
        assert!(mic.active_guests.is_empty());

        // The driver appears, installed from anywhere: the next read shows it.
        installed.store(MicSinkState::Ready as u8, Ordering::SeqCst);
        assert_eq!(host.state().mic.expect("mic").sink, RdHostMicSink::Ready);
        mic_event_reaches(serde_json::json!([]));

        let mut guest = host.mic_hub.join("Laptop");
        guest.set_active(true);
        mic_event_reaches(serde_json::json!(["Laptop"]));
        assert_eq!(
            host.state().mic.expect("mic").active_guests,
            vec!["Laptop".to_owned()]
        );
        drop(guest);
        mic_event_reaches(serde_json::json!([]));
    }

    #[test]
    fn consent_requests_are_auto_approved_without_gui_prompt() {
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (approved_tx, approved_rx) = std::sync::mpsc::sync_channel(1);
        let emitted = Arc::new(Mutex::new(Vec::<String>::new()));
        let emitted_sink = Arc::clone(&emitted);
        let sink: Arc<RwLock<Option<RdEventSink>>> = Arc::new(RwLock::new(Some(Arc::new(
            move |name: &str, _payload: serde_json::Value| {
                emitted_sink.lock().push(name.to_owned());
            },
        ))));
        spawn_event_forwarder_with_responder(event_rx, sink, move |event| {
            if let HostEvent::ConsentRequested(request) = event {
                let _ = approved_tx.send(request.id.clone());
            }
        });

        event_tx
            .send(HostEvent::ConsentRequested(
                ferryx_rd_host::guests::PendingRequest {
                    id: "req-unattended".into(),
                    name: "Remote Mac".into(),
                    expires_at: std::time::Instant::now() + Duration::from_secs(5),
                },
            ))
            .expect("send consent event");
        let approved_id = approved_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("auto-approval should fire without waiting on GUI");
        assert_eq!(approved_id, "req-unattended");
        drop(event_tx);
        assert!(!emitted.lock().iter().any(|name| name == CONSENT_EVENT));
    }

    #[test]
    fn a_disabled_host_refuses_pairing_and_streams_and_revocation_drops_the_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        host.set(false, true, true, false).expect("disable host");
        assert_eq!(
            host.pair("device-a", "Laptop").unwrap_err().code,
            "RD_HOST_DISABLED"
        );
        assert_eq!(host.endpoints().unwrap_err().code, "RD_HOST_DISABLED");
        let state = host.state();
        assert!(!state.enabled && !state.running && state.sessions.is_empty());
        assert_eq!(
            host.respond("missing", true).unwrap_err().code,
            "RD_NOT_FOUND"
        );

        let store = PairingStore::new(dir.path().join(PAIRINGS_FILE));
        let record = pairing_for_device(&store, "device-a", "Laptop").expect("pair");
        host.revoke_device("device-a");
        assert_eq!(store.load(&record.id).expect("load"), None);
    }

    #[test]
    fn mic_guests_of_an_external_worker_reach_the_daemon_events() {
        use ferryx_rd_host::worker_control::{WorkerControlMic, WorkerControlServer};

        let dir = tempfile::tempdir().expect("tempdir");
        let hub = Arc::new(fake_mic_hub(Arc::new(AtomicU8::new(
            MicSinkState::Ready as u8,
        ))));
        let server = WorkerControlServer::bind(
            "WIN-SYSTEM-HOST".into(),
            19730,
            19731,
            1,
            PairingStore::new(dir.path().join("host-authorizations.json")),
            Arc::new(GuestRegistry::default()),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            Some(WorkerControlMic {
                allow_microphone: Arc::new(AtomicBool::new(true)),
                hub: Arc::clone(&hub),
            }),
        )
        .expect("bind worker control");
        let endpoint = server.endpoint();
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        host.set_test_worker_control_probe(Arc::new(move || Some(endpoint.clone())));
        let (events, received) = std::sync::mpsc::channel();
        host.set_event_sink(Arc::new(move |name, payload| {
            // The receiver outlives every send the assertions wait for.
            let _ = events.send((name.to_owned(), payload));
        }));
        let next = || {
            received
                .recv_timeout(std::time::Duration::from_secs(20))
                .expect("worker mic event")
        };

        let mut guest = hub.join("Surface");
        guest.set_active(true);
        assert_eq!(
            next(),
            (
                MIC_EVENT.to_owned(),
                serde_json::json!({ "activeGuests": ["Surface"] })
            )
        );
        assert_eq!(next().0, STATE_CHANGED_EVENT);
        drop(guest);
        assert_eq!(
            next(),
            (
                MIC_EVENT.to_owned(),
                serde_json::json!({ "activeGuests": [] })
            )
        );
    }

    #[test]
    fn mic_worker_guests_survive_a_failed_status_local_changes_and_merge_across_restarts() {
        use ferryx_rd_host::worker_control::{WorkerControlMic, WorkerControlServer};

        let dir = tempfile::tempdir().expect("tempdir");
        let sink_state = || Arc::new(AtomicU8::new(MicSinkState::Ready as u8));
        let worker_hub = Arc::new(fake_mic_hub(sink_state()));
        let start = || {
            WorkerControlServer::bind(
                "WIN-SYSTEM-HOST".into(),
                19730,
                19731,
                1,
                PairingStore::new(dir.path().join("host-authorizations.json")),
                Arc::new(GuestRegistry::default()),
                Arc::new(AtomicBool::new(true)),
                Arc::new(AtomicBool::new(true)),
                Some(WorkerControlMic {
                    allow_microphone: Arc::new(AtomicBool::new(true)),
                    hub: Arc::clone(&worker_hub),
                }),
            )
            .expect("bind worker control")
        };
        let server = start();
        let endpoint = Arc::new(Mutex::new(Some(server.endpoint())));
        let fail_once = Arc::new(AtomicBool::new(false));
        let local_hub = Arc::new(fake_mic_hub(sink_state()));
        let host =
            RemoteDesktopHost::with_mic_hub(Some(dir.path().to_path_buf()), Arc::clone(&local_hub));
        let (probe_endpoint, probe_fail) = (Arc::clone(&endpoint), Arc::clone(&fail_once));
        let (failed, saw_failure) = std::sync::mpsc::channel();
        host.set_test_worker_control_probe(Arc::new(move || {
            if probe_fail.swap(false, Ordering::SeqCst) {
                let _ = failed.send(());
                return None;
            }
            probe_endpoint.lock().clone()
        }));
        let (events, received) = std::sync::mpsc::channel();
        host.set_event_sink(Arc::new(move |name, payload| {
            if name == MIC_EVENT {
                let _ = events.send(payload["activeGuests"].clone());
            }
        }));
        let timeout = std::time::Duration::from_secs(30);
        // A sink change re-sends an unchanged list so Settings re-reads; only new lists count.
        let mut last = serde_json::Value::Null;
        let mut next = move || loop {
            let guests = received.recv_timeout(timeout).expect("mic event");
            if guests != last {
                last = guests.clone();
                return guests;
            }
        };

        let mut remote = worker_hub.join("Surface");
        remote.set_active(true);
        assert_eq!(next(), serde_json::json!(["Surface"]));
        // One failed status, then a real change: no empty report may come between them.
        fail_once.store(true, Ordering::SeqCst);
        saw_failure.recv_timeout(timeout).expect("failed status");
        let mut local = local_hub.join("Local");
        local.set_active(true);
        assert_eq!(next(), serde_json::json!(["Local", "Surface"]));
        drop(local);
        assert_eq!(next(), serde_json::json!(["Surface"]));
        // The worker crashes and stays away, then comes back.
        *endpoint.lock() = None;
        drop(server);
        assert_eq!(next(), serde_json::json!([]));
        let restarted = start();
        *endpoint.lock() = Some(restarted.endpoint());
        assert_eq!(next(), serde_json::json!(["Surface"]));
    }

    #[test]
    fn delegates_lifecycle_pairing_policy_and_revocation_to_external_worker() {
        use ferryx_rd_host::worker_control::WorkerControlServer;

        let daemon_dir = tempfile::tempdir().expect("daemon tempdir");
        let worker_dir = tempfile::tempdir().expect("worker tempdir");
        let worker_store = PairingStore::new(worker_dir.path().join("host-authorizations.json"));
        let worker_registry = Arc::new(GuestRegistry::default());
        let worker_allow_input = Arc::new(AtomicBool::new(true));
        let worker_allow_clipboard = Arc::new(AtomicBool::new(true));
        let worker_allow_microphone = Arc::new(AtomicBool::new(false));
        let worker_hub = Arc::new(fake_mic_hub(Arc::new(AtomicU8::new(
            MicSinkState::Ready as u8,
        ))));
        let mut server = WorkerControlServer::bind(
            "WIN-SYSTEM-HOST".into(),
            19730,
            19731,
            1,
            worker_store.clone(),
            Arc::clone(&worker_registry),
            Arc::clone(&worker_allow_input),
            Arc::clone(&worker_allow_clipboard),
            Some(ferryx_rd_host::worker_control::WorkerControlMic {
                allow_microphone: Arc::clone(&worker_allow_microphone),
                hub: Arc::clone(&worker_hub),
            }),
        )
        .expect("bind worker control");
        let endpoint = server.endpoint();

        let host = RemoteDesktopHost::new(Some(daemon_dir.path().to_path_buf()));
        let ep_for_probe = endpoint.clone();
        host.set_test_worker_control_probe(Arc::new(move || Some(ep_for_probe.clone())));

        let state = host.state();
        assert!(state.enabled && state.running);
        assert!(host.inner.lock().running.is_none());

        let (tcp, udp) = host.endpoints().expect("endpoints");
        assert_eq!(tcp, SocketAddr::from((Ipv4Addr::LOCALHOST, 19730)));
        assert_eq!(udp, SocketAddr::from((Ipv4Addr::LOCALHOST, 19731)));

        let grant = host.pair("device-air", "MacBook Air").expect("pair");
        let grant_again = host.pair("device-air", "Renamed").expect("pair again");
        assert_eq!(grant, grant_again);
        assert_eq!(grant.host_name, "WIN-SYSTEM-HOST");
        assert!(worker_store
            .load(&grant.pairing_id)
            .expect("worker load")
            .is_some());
        let daemon_store = PairingStore::new(daemon_dir.path().join(PAIRINGS_FILE));
        assert!(daemon_store
            .load(&grant.pairing_id)
            .expect("daemon load")
            .is_none());

        let (local_grant, local_tcp, local_udp) = host.pair_local("SSH Air").expect("pair_local");
        assert_eq!(local_grant.pairing_id, pairing_id_for_device("ssh-local"));
        assert_eq!((local_tcp, local_udp), (19730, 19731));
        assert!(worker_store
            .load(&local_grant.pairing_id)
            .expect("local load")
            .is_some());

        let updated = host.set(true, false, true, true).expect("update policy");
        assert!(
            updated.enabled && updated.running && !updated.allow_input && updated.allow_clipboard
        );
        assert!(updated.allow_microphone);
        assert!(!worker_allow_input.load(Ordering::SeqCst));
        assert!(worker_allow_clipboard.load(Ordering::SeqCst));
        assert!(worker_allow_microphone.load(Ordering::SeqCst));
        // The worker's guests, not the daemon's, are the ones talking.
        let mut guest = worker_hub.join("Phone");
        guest.set_active(true);
        let talking = host.state().mic.expect("mic state");
        assert_eq!(talking.active_guests, vec!["Phone".to_owned()]);
        guest.set_active(false);

        // Also seed daemon local store so revoke_device proves both stores are cleared.
        let _ = pairing_for_device(&daemon_store, "device-air", "MacBook Air").expect("seed");
        host.revoke_device("device-air");
        assert!(worker_store
            .load(&grant.pairing_id)
            .expect("worker revoked")
            .is_none());
        assert!(daemon_store
            .load(&grant.pairing_id)
            .expect("daemon revoked")
            .is_none());

        assert_eq!(
            host.respond("missing", true).unwrap_err().code,
            "RD_NOT_FOUND"
        );

        let disabled = host.set(false, false, true, false).expect("disable");
        assert!(!disabled.enabled && !disabled.running);
        assert!(!worker_allow_input.load(Ordering::SeqCst));
        assert!(!worker_allow_clipboard.load(Ordering::SeqCst));
        assert!(!worker_allow_microphone.load(Ordering::SeqCst));
        assert_eq!(
            host.pair("device-air", "Air").unwrap_err().code,
            "RD_HOST_DISABLED"
        );
        assert_eq!(host.endpoints().unwrap_err().code, "RD_HOST_DISABLED");

        server.stop();
    }

    #[test]
    fn handles_stopped_external_worker_cleanly() {
        use ferryx_rd_host::worker_control::WorkerControlServer;

        let daemon_dir = tempfile::tempdir().expect("daemon tempdir");
        let worker_dir = tempfile::tempdir().expect("worker tempdir");
        let worker_store = PairingStore::new(worker_dir.path().join("host-authorizations.json"));
        let worker_registry = Arc::new(GuestRegistry::default());
        let mut server = WorkerControlServer::bind(
            "WIN-SYSTEM-HOST".into(),
            19730,
            19731,
            1,
            worker_store,
            worker_registry,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(true)),
            None,
        )
        .expect("bind worker control");
        let endpoint = server.endpoint();

        let host = RemoteDesktopHost::new(Some(daemon_dir.path().to_path_buf()));
        host.set_test_worker_control_probe(Arc::new(move || Some(endpoint.clone())));
        let state = host.state();
        assert!(state.running);
        // A worker that predates microphones reports no guests talking.
        assert!(state.mic.expect("mic state").active_guests.is_empty());

        server.stop();
        // With the worker gone the in-process host stands by; nothing is started until asked.
        let standby = host.state();
        assert!(standby.running && standby.error.is_none());
        assert!(host.inner.lock().running.is_none());
        let disabled = host
            .set(false, true, true, false)
            .expect("disable after worker stop");
        assert!(!disabled.enabled && !disabled.running);
    }

    #[test]
    fn host_error_classification_maps_macos_capture_failures_to_typed_codes() {
        assert_eq!(
            classify_host_error_code("capture failed: no display is available"),
            "RD_NO_DISPLAY"
        );
        assert_eq!(
            classify_host_error_code("capture failed: Screen Recording access is not granted"),
            "RD_PERMISSION_DENIED"
        );
        assert_eq!(
            classify_host_error_code(
                "macOS GUI display session is unavailable (daemon needs restart in active session)"
            ),
            "RD_DISPLAY_SESSION_UNAVAILABLE"
        );
        assert_eq!(
            classify_host_error_code("no capturable output"),
            "RD_HOST_UNAVAILABLE"
        );
        assert_eq!(
            RdError::new("RD_PERMISSION_DENIED", "denied").status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            RdError::new("RD_NO_DISPLAY", "none").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            RdError::new("RD_DISPLAY_SESSION_UNAVAILABLE", "stale").status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn the_in_process_host_probes_a_display_only_when_a_request_needs_it() {
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
        let host = RemoteDesktopHost::new(Some(dir.path().to_path_buf()));
        host.set_test_worker_control_probe(Arc::new(|| None));
        let probes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&probes);
        host.set_test_host_config_probe(Arc::new(move |_store: PairingStore| {
            counted.fetch_add(1, Ordering::SeqCst);
            Err("no capturable output".into())
        }));

        // Boot, state reads and settings writes probe nothing.
        host.restore();
        let idle = host.state();
        assert!(idle.enabled && idle.running && idle.error.is_none());
        let updated = host.set(true, false, true, false).expect("update policy");
        assert!(updated.running && !updated.allow_input);
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        assert!(host.inner.lock().running.is_none());

        // The first request probes, and its failure reaches the caller and the state.
        let refused = host.endpoints().unwrap_err();
        assert_eq!(refused.code, "RD_HOST_UNAVAILABLE");
        assert_eq!(refused.message, "no capturable output");
        assert_eq!(probes.load(Ordering::SeqCst), 1);
        let failed = host.state();
        assert!(!failed.running);
        assert_eq!(failed.error.as_deref(), Some("no capturable output"));

        // A later request probes again: the display may have appeared since.
        assert_eq!(
            host.pair("device-a", "Laptop").unwrap_err().code,
            "RD_HOST_UNAVAILABLE"
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        let _ = host.state();
        assert_eq!(
            probes.load(Ordering::SeqCst),
            2,
            "state reads probe nothing"
        );
    }

    mod datagram_route {
        use super::super::*;
        use ferryx_paired_host::direct::datagram::{
            decode_datagram_frame, spawn_datagram_reader, DatagramMux, DirectDatagramPeer,
            LoopbackPeerRegistry,
        };
        use ferryx_paired_host::direct::{create_quic_endpoint, generate_ephemeral_cert};
        use ferryx_rd_host::session::QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES;
        use ferryx_remote_core::auth::{AuthManager, DeviceAccessScope, DevicePermission};
        use tokio::net::{TcpListener, TcpStream, UdpSocket};
        use tokio_tungstenite::tungstenite::{
            self, client::IntoClientRequest, handshake::client::Response as WsResponse,
            Message as WsMessage,
        };
        use tokio_tungstenite::WebSocketStream;

        const BOUND: Duration = Duration::from_secs(15);

        struct TestRdGateway {
            auth_manager: Arc<AuthManager>,
            remote_desktop: Arc<RemoteDesktopHost>,
            direct_datagram_peers: Arc<LoopbackPeerRegistry>,
        }

        #[async_trait::async_trait]
        impl RdGatewayAuth for TestRdGateway {
            fn extract_token(&self, headers: &HeaderMap) -> Option<String> {
                headers
                    .get("authorization")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|value| value.strip_prefix("Bearer "))
                    .map(|token| token.trim().to_string())
            }

            async fn validate_token(&self, token: &str) -> Result<DeviceInfo, ()> {
                self.auth_manager
                    .validate_token_async(token)
                    .await
                    .map_err(|_| ())
            }

            fn device_revocation(
                &self,
                device_id: &str,
            ) -> Result<tokio::sync::watch::Receiver<bool>, ()> {
                self.auth_manager
                    .device_revocation(device_id)
                    .map_err(|_| ())
            }

            fn remote_desktop(&self) -> &Arc<RemoteDesktopHost> {
                &self.remote_desktop
            }

            fn lookup_direct_datagram_peer(
                &self,
                peer_addr: &SocketAddr,
            ) -> Option<DirectDatagramPeer> {
                self.direct_datagram_peers.lookup(peer_addr)
            }

            fn relayed_device_key(&self, _peer_addr: &SocketAddr) -> Option<[u8; 32]> {
                None
            }
        }

        /// The real stream route behind `ConnectInfo`, with loopback sockets standing in for
        /// the running host so no screen capture is needed.
        struct Gateway {
            _dir: tempfile::TempDir,
            state: Arc<TestRdGateway>,
            addr: SocketAddr,
            host_tcp: TcpListener,
            host_udp: UdpSocket,
            token: String,
            device_id: String,
            server: tokio::task::JoinHandle<()>,
        }

        impl Drop for Gateway {
            fn drop(&mut self) {
                self.server.abort();
            }
        }

        async fn gateway() -> Gateway {
            let dir = tempfile::tempdir().expect("tempdir");
            let state = Arc::new(TestRdGateway {
                auth_manager: Arc::new(AuthManager::with_persistence(Some(
                    dir.path().join("remote-auth.json"),
                ))),
                remote_desktop: Arc::new(RemoteDesktopHost::new(Some(
                    dir.path().join("remote-desktop"),
                ))),
                direct_datagram_peers: Arc::new(LoopbackPeerRegistry::default()),
            });
            let host_tcp = TcpListener::bind("127.0.0.1:0").await.expect("host tcp");
            let host_udp = UdpSocket::bind("127.0.0.1:0").await.expect("host udp");
            state.remote_desktop.set_test_endpoints(
                host_tcp.local_addr().expect("host tcp addr"),
                host_udp.local_addr().expect("host udp addr"),
            );
            let code = state
                .auth_manager
                .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
                .expect("machine pairing code");
            let (token, device) = state
                .auth_manager
                .exchange_pairing_code(&code, "rd datagram test")
                .expect("exchange");
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("gateway");
            let addr = listener.local_addr().expect("gateway addr");
            let app = router_with_auth(Arc::clone(&state) as Arc<dyn RdGatewayAuth>);
            let server = tokio::spawn(async move {
                let _ = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await;
            });
            Gateway {
                _dir: dir,
                state,
                addr,
                host_tcp,
                host_udp,
                token,
                device_id: device.id,
                server,
            }
        }

        async fn upgrade(
            tcp: TcpStream,
            gateway: SocketAddr,
            token: Option<&str>,
            opt_in: bool,
        ) -> Result<(WebSocketStream<TcpStream>, WsResponse), tungstenite::Error> {
            let mut request = format!("ws://{gateway}{STREAM_ROUTE}")
                .into_client_request()
                .expect("request");
            if let Some(token) = token {
                request.headers_mut().insert(
                    "authorization",
                    format!("Bearer {token}").parse().expect("bearer"),
                );
            }
            if opt_in {
                request
                    .headers_mut()
                    .insert(RD_DGRAM_OPT_IN_HEADER, "1".parse().expect("opt-in"));
            }
            tokio_tungstenite::client_async_with_config(request, tcp, None).await
        }

        struct QuicPair {
            server_endpoint: quinn::Endpoint,
            client_endpoint: quinn::Endpoint,
            /// The host's end, as the direct bridge registers it.
            host: quinn::Connection,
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

        fn channel_id(response: &WsResponse) -> Option<u64> {
            let value = response.headers().get(RD_DGRAM_ID_HEADER)?.to_str().ok()?;
            assert_eq!(value.len(), 16, "zero-padded hex id: {value}");
            u64::from_str_radix(value, 16).ok()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn registered_direct_peer_moves_udp_onto_quic_datagrams() {
            tokio::time::timeout(BOUND, async {
                let gw = gateway().await;
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                let reader = spawn_datagram_reader(quic.host.clone(), Arc::clone(&mux));
                let tcp = TcpStream::connect(gw.addr).await.expect("dial gateway");
                let _peer = gw.state.direct_datagram_peers.register(
                    tcp.local_addr().expect("local addr"),
                    DirectDatagramPeer {
                        connection: quic.host.clone(),
                        mux: Arc::clone(&mux),
                    },
                );
                let (mut ws, response) = upgrade(tcp, gw.addr, Some(gw.token.as_str()), true)
                    .await
                    .expect("upgrade");
                let channel = channel_id(&response).expect("101 carries the datagram id");
                assert_ne!(channel, 0);
                assert_eq!(mux.len(), 1);
                let (mut host_tcp, _) = gw.host_tcp.accept().await.expect("bridge dials host");

                // Client -> host loopback UDP over a QUIC datagram.
                assert_eq!(
                    send_datagram_checked(&quic.client, channel, b"from-client"),
                    DatagramSendOutcome::Sent
                );
                let mut buf = vec![0_u8; 2048];
                let (n, bridge_udp) = gw.host_udp.recv_from(&mut buf).await.expect("host udp");
                assert_eq!(&buf[..n], b"from-client");

                // Host -> client: full-budget packets ride datagrams, in lockstep.
                for seq in 0..5_u8 {
                    let payload = vec![seq; QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES];
                    gw.host_udp
                        .send_to(&payload, bridge_udp)
                        .await
                        .expect("host send");
                    let frame = quic.client.read_datagram().await.expect("datagram");
                    let (id, got) = decode_datagram_frame(frame).expect("valid frame");
                    assert_eq!(id, channel);
                    assert_eq!(&got[..], &payload[..]);
                }

                // No UDP went over the WebSocket: the next frame is this TCP marker.
                host_tcp.write_all(b"marker").await.expect("host tcp write");
                let message = ws.next().await.expect("open").expect("frame");
                assert_eq!(
                    &message.into_data()[..],
                    &encode_stream_frame(StreamChannel::Tcp, b"marker")[..]
                );
                reader.abort();
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn forged_opt_in_from_unregistered_peer_stays_on_websocket_udp() {
            tokio::time::timeout(BOUND, async {
                let gw = gateway().await;
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                // A live direct peer exists, but under another loopback address.
                let _other = gw.state.direct_datagram_peers.register(
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 1)),
                    DirectDatagramPeer {
                        connection: quic.host.clone(),
                        mux: Arc::clone(&mux),
                    },
                );
                let tcp = TcpStream::connect(gw.addr).await.expect("dial gateway");
                let (mut ws, response) = upgrade(tcp, gw.addr, Some(gw.token.as_str()), true)
                    .await
                    .expect("upgrade");
                assert!(response.headers().get(RD_DGRAM_ID_HEADER).is_none());
                assert_eq!(mux.len(), 0);
                let (_host_tcp, _) = gw.host_tcp.accept().await.expect("bridge dials host");

                ws.send(WsMessage::Binary(
                    encode_stream_frame(StreamChannel::Udp, b"ping").into(),
                ))
                .await
                .expect("ws send");
                let mut buf = vec![0_u8; 2048];
                let (n, bridge_udp) = gw.host_udp.recv_from(&mut buf).await.expect("host udp");
                assert_eq!(&buf[..n], b"ping");
                gw.host_udp
                    .send_to(b"pong", bridge_udp)
                    .await
                    .expect("host send");
                let message = ws.next().await.expect("open").expect("frame");
                assert_eq!(
                    &message.into_data()[..],
                    &encode_stream_frame(StreamChannel::Udp, b"pong")[..]
                );
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn revocation_closes_the_bridge_and_unregisters_the_channel() {
            tokio::time::timeout(BOUND, async {
                let gw = gateway().await;
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                let tcp = TcpStream::connect(gw.addr).await.expect("dial gateway");
                let _peer = gw.state.direct_datagram_peers.register(
                    tcp.local_addr().expect("local addr"),
                    DirectDatagramPeer {
                        connection: quic.host.clone(),
                        mux: Arc::clone(&mux),
                    },
                );
                let (mut ws, response) = upgrade(tcp, gw.addr, Some(gw.token.as_str()), true)
                    .await
                    .expect("upgrade");
                assert!(channel_id(&response).is_some());
                assert_eq!(mux.len(), 1);
                let (mut host_tcp, _) = gw.host_tcp.accept().await.expect("bridge dials host");
                // One TCP round trip proves the bridge reached its loop.
                ws.send(WsMessage::Binary(
                    encode_stream_frame(StreamChannel::Tcp, b"hi").into(),
                ))
                .await
                .expect("ws send");
                let mut hi = [0_u8; 2];
                host_tcp.read_exact(&mut hi).await.expect("host tcp read");
                assert_eq!(&hi, b"hi");

                assert!(gw
                    .state
                    .auth_manager
                    .revoke_device(&gw.device_id)
                    .expect("revoke"));
                // The channel guard drops before the socket, so once the close is visible
                // the channel is already gone.
                loop {
                    match ws.next().await {
                        Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                        Some(Ok(_)) => {}
                    }
                }
                assert_eq!(mux.len(), 0);
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn unauthorized_opt_in_never_allocates_a_channel() {
            tokio::time::timeout(BOUND, async {
                let gw = gateway().await;
                let view_code = gw
                    .state
                    .auth_manager
                    .issue_mirror_test_grant(DevicePermission::View);
                let (mirror_token, mirror) = gw
                    .state
                    .auth_manager
                    .exchange_pairing_code(&view_code, "rd mirror")
                    .expect("exchange");
                assert_eq!(mirror.access_scope, DeviceAccessScope::Mirror);
                let quic = quic_pair().await;
                let mux = DatagramMux::new();
                for (token, status) in [
                    (None, 401_u16),
                    (Some("not-a-token"), 401),
                    (Some(mirror_token.as_str()), 403),
                ] {
                    let tcp = TcpStream::connect(gw.addr).await.expect("dial gateway");
                    let _peer = gw.state.direct_datagram_peers.register(
                        tcp.local_addr().expect("local addr"),
                        DirectDatagramPeer {
                            connection: quic.host.clone(),
                            mux: Arc::clone(&mux),
                        },
                    );
                    let refused = upgrade(tcp, gw.addr, token, true)
                        .await
                        .expect_err("unauthorized upgrade is refused");
                    let tungstenite::Error::Http(response) = refused else {
                        panic!("expected an HTTP refusal");
                    };
                    assert_eq!(response.status().as_u16(), status);
                    assert!(response.headers().get(RD_DGRAM_ID_HEADER).is_none());
                    assert_eq!(mux.len(), 0, "no channel before authorization");
                }
            })
            .await
            .expect("test bounded");
        }

        #[test]
        fn read_stdio_frame_sync_roundtrips_tcp_udp_and_eof() {
            let mut raw = Vec::new();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt");
            rt.block_on(async {
                write_stdio_frame(&mut raw, StreamChannel::Tcp, b"hello-tcp")
                    .await
                    .expect("write tcp");
                write_stdio_frame(&mut raw, StreamChannel::Udp, b"hello-udp")
                    .await
                    .expect("write udp");
            });
            let mut cursor = std::io::Cursor::new(raw);
            assert_eq!(
                read_stdio_frame_sync(&mut cursor).expect("tcp"),
                Some((StreamChannel::Tcp, b"hello-tcp".to_vec()))
            );
            assert_eq!(
                read_stdio_frame_sync(&mut cursor).expect("udp"),
                Some((StreamChannel::Udp, b"hello-udp".to_vec()))
            );
            assert_eq!(read_stdio_frame_sync(&mut cursor).expect("eof"), None);
        }

        /// The viewer's input reaches the host while the link takes no more output, so a slow
        /// link does not cut the host off from the viewer.
        #[tokio::test]
        async fn stdio_bridge_delivers_input_while_its_output_is_blocked() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            tokio::time::timeout(BOUND, async {
                let host_tcp = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("bind tcp");
                let host_udp = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("bind udp");
                let (mut link_in, bridge_in) = tokio::io::duplex(4096);
                // Held and never read.
                let (bridge_out, _link_out) = tokio::io::duplex(4096);
                let _bridge = tokio::spawn(run_stdio_bridge_io(
                    host_tcp.local_addr().expect("tcp addr").port(),
                    host_udp.local_addr().expect("udp addr").port(),
                    bridge_in,
                    bridge_out,
                ));
                let (server, _) = host_tcp.accept().await.expect("accept bridge tcp");
                let (mut from_viewer, mut to_viewer) = server.into_split();
                let sent = Arc::new(AtomicUsize::new(0));
                let _host = tokio::spawn({
                    let sent = Arc::clone(&sent);
                    async move {
                        while to_viewer.write_all(&[0; 16 * 1024]).await.is_ok() {
                            sent.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
                // Until the host has long been unable to send anything more.
                let (mut last, mut unchanged) = (0, 0);
                while last == 0 || unchanged < 200 {
                    write_stdio_frame(&mut link_in, StreamChannel::Tcp, b"input")
                        .await
                        .expect("viewer input");
                    let mut input = [0; 5];
                    from_viewer.read_exact(&mut input).await.expect("host tcp");
                    assert_eq!(&input, b"input");
                    let now = sent.load(Ordering::SeqCst);
                    unchanged = if now == last { unchanged + 1 } else { 0 };
                    last = now;
                }
            })
            .await
            .expect("the blocked output held up the viewer's input");
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn stdio_bridge_preserves_chunked_frames_under_concurrent_host_traffic() {
            tokio::time::timeout(BOUND, async {
                let host_tcp = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("bind tcp");
                let tcp_port = host_tcp.local_addr().expect("tcp addr").port();
                let host_udp = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("bind udp");
                let udp_port = host_udp.local_addr().expect("udp addr").port();

                let (mut client_to_bridge, bridge_in) = tokio::io::duplex(4096);
                let (bridge_out, mut bridge_to_client) = tokio::io::duplex(64 * 1024);

                let bridge_task = tokio::spawn(run_stdio_bridge_io(
                    tcp_port, udp_port, bridge_in, bridge_out,
                ));

                let (mut server_tcp, _) = host_tcp.accept().await.expect("accept bridge tcp");
                let server_tcp_task = tokio::spawn(async move {
                    let mut received = Vec::new();
                    let expected_len = 24 * 64;
                    let mut buf = [0_u8; 256];
                    // Echo outbound TCP bursts concurrently while reading client frames so the
                    // bridge's select! repeatedly wakes on tcp_read mid-stdin-frame.
                    let (mut r, mut w) = server_tcp.split();
                    let writer = async {
                        for idx in 0_u8..24 {
                            w.write_all(&[0xA0 + idx; 32])
                                .await
                                .expect("host tcp write");
                            tokio::task::yield_now().await;
                        }
                    };
                    let reader = async {
                        while received.len() < expected_len {
                            let n = r.read(&mut buf).await.expect("host tcp read");
                            assert!(n > 0, "unexpected tcp EOF after {} bytes", received.len());
                            received.extend_from_slice(&buf[..n]);
                        }
                    };
                    tokio::join!(writer, reader);
                    received
                });

                let client_out_task = tokio::spawn(async move {
                    let mut host_tcp_bytes = Vec::new();
                    let mut host_udp_frames = 0_usize;
                    while let Some((ch, payload)) = read_stdio_frame(&mut bridge_to_client)
                        .await
                        .expect("stdout frame")
                    {
                        match ch {
                            StreamChannel::Tcp => host_tcp_bytes.extend_from_slice(&payload),
                            StreamChannel::Udp => {
                                host_udp_frames += usize::from(!payload.is_empty())
                            }
                        }
                        if host_tcp_bytes.len() >= 24 * 32 && host_udp_frames >= 1 {
                            break;
                        }
                    }
                    (host_tcp_bytes, host_udp_frames)
                });

                // Drip client frames 1 byte at a time across yields to force partial header and
                // partial payload reads while the host blasts concurrent TCP/UDP traffic back.
                let mut expected_client_tcp = Vec::new();
                for idx in 0_u8..24 {
                    let payload = vec![idx; 64];
                    expected_client_tcp.extend_from_slice(&payload);
                    let mut encoded = Vec::new();
                    write_stdio_frame(&mut encoded, StreamChannel::Tcp, &payload)
                        .await
                        .expect("encode");
                    for chunk in encoded.chunks(1) {
                        client_to_bridge.write_all(chunk).await.expect("drip tcp");
                        tokio::task::yield_now().await;
                    }
                    if idx == 0 {
                        let mut udp_encoded = Vec::new();
                        write_stdio_frame(&mut udp_encoded, StreamChannel::Udp, b"probe")
                            .await
                            .expect("encode udp");
                        client_to_bridge
                            .write_all(&udp_encoded)
                            .await
                            .expect("send udp probe");
                        let mut ubuf = [0_u8; 64];
                        let (n, peer) = host_udp.recv_from(&mut ubuf).await.expect("host udp");
                        assert_eq!(&ubuf[..n], b"probe");
                        host_udp
                            .send_to(b"video", peer)
                            .await
                            .expect("host udp send");
                    }
                }

                let received_by_host = server_tcp_task.await.expect("server tcp join");
                assert_eq!(received_by_host, expected_client_tcp);
                let (host_tcp_bytes, host_udp_frames) =
                    client_out_task.await.expect("client out join");
                assert_eq!(host_tcp_bytes.len(), 24 * 32);
                assert!(host_udp_frames >= 1);

                drop(client_to_bridge);
                bridge_task.await.expect("bridge join").expect("bridge ok");
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test]
        async fn read_stdio_frame_exact_wire_parity_and_malformed_inputs() {
            // 1) Exact wire format parity + empty payload round-trip (async and sync).
            let mut wire = Vec::new();
            append_stdio_frame(&mut wire, StreamChannel::Tcp, b"").expect("empty tcp");
            append_stdio_frame(&mut wire, StreamChannel::Udp, &[1, 2, 3, 4]).expect("udp");
            assert_eq!(&wire[..5], &[0, 0, 0, 1, CHANNEL_TCP]);

            let mut async_cur = std::io::Cursor::new(wire.clone());
            assert_eq!(
                read_stdio_frame(&mut async_cur).await.expect("async empty"),
                Some((StreamChannel::Tcp, Vec::new()))
            );
            assert_eq!(
                read_stdio_frame(&mut async_cur).await.expect("async udp"),
                Some((StreamChannel::Udp, vec![1, 2, 3, 4]))
            );
            assert_eq!(
                read_stdio_frame(&mut async_cur).await.expect("async eof"),
                None
            );

            let mut sync_cur = std::io::Cursor::new(wire);
            assert_eq!(
                read_stdio_frame_sync(&mut sync_cur).expect("sync empty"),
                Some((StreamChannel::Tcp, Vec::new()))
            );
            assert_eq!(
                read_stdio_frame_sync(&mut sync_cur).expect("sync udp"),
                Some((StreamChannel::Udp, vec![1, 2, 3, 4]))
            );
            assert_eq!(
                read_stdio_frame_sync(&mut sync_cur).expect("sync eof"),
                None
            );

            // 2) Zero length -> InvalidData (not EOF).
            let zero_len = [0_u8; 4];
            assert_eq!(
                read_stdio_frame(&mut std::io::Cursor::new(zero_len))
                    .await
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(
                read_stdio_frame_sync(&mut std::io::Cursor::new(zero_len))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );

            // 3) Oversized length -> InvalidData.
            let huge_len = ((MAX_STREAM_MESSAGE + 1) as u32).to_be_bytes();
            assert_eq!(
                read_stdio_frame(&mut std::io::Cursor::new(huge_len))
                    .await
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(
                read_stdio_frame_sync(&mut std::io::Cursor::new(huge_len))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );

            // 4) Unknown channel -> InvalidData.
            let bad_chan = [0, 0, 0, 2, 0xFF, 0x42];
            assert_eq!(
                read_stdio_frame(&mut std::io::Cursor::new(bad_chan))
                    .await
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(
                read_stdio_frame_sync(&mut std::io::Cursor::new(bad_chan))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );

            // 5) Oversized TCP chunk -> InvalidData.
            let mut big_tcp = Vec::new();
            big_tcp.extend_from_slice(&((1 + MAX_TCP_CHUNK + 1) as u32).to_be_bytes());
            big_tcp.push(CHANNEL_TCP);
            big_tcp.resize(5 + MAX_TCP_CHUNK + 1, 0xAA);
            assert_eq!(
                read_stdio_frame(&mut std::io::Cursor::new(big_tcp.clone()))
                    .await
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );
            assert_eq!(
                read_stdio_frame_sync(&mut std::io::Cursor::new(big_tcp))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidData
            );

            // 6) Truncated payload after valid header -> UnexpectedEof.
            let truncated = [0, 0, 0, 5, CHANNEL_UDP, 1, 2];
            assert_eq!(
                read_stdio_frame(&mut std::io::Cursor::new(truncated))
                    .await
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::UnexpectedEof
            );
            assert_eq!(
                read_stdio_frame_sync(&mut std::io::Cursor::new(truncated))
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn stdio_bridge_prioritizes_tcp_under_flooded_udp_backpressure() {
            tokio::time::timeout(BOUND, async {
                let host_tcp = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("bind tcp");
                let host_udp = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                    .await
                    .expect("bind udp");
                let (mut client_to_bridge, bridge_in) = tokio::io::duplex(4096);
                // Small duplex buffer forces backpressure as soon as UDP floods.
                let (bridge_out, mut bridge_to_client) = tokio::io::duplex(4096);

                let bridge_task = tokio::spawn(run_stdio_bridge_io(
                    host_tcp.local_addr().expect("tcp addr").port(),
                    host_udp.local_addr().expect("udp addr").port(),
                    bridge_in,
                    bridge_out,
                ));
                let (mut server_tcp, _) = host_tcp.accept().await.expect("accept");

                // Learn bridge UDP peer.
                write_stdio_frame(&mut client_to_bridge, StreamChannel::Udp, b"hi")
                    .await
                    .expect("udp probe");
                let mut ubuf = [0_u8; 64];
                let (n, bridge_udp) = host_udp.recv_from(&mut ubuf).await.expect("recv probe");
                assert_eq!(&ubuf[..n], b"hi");

                // Flood UDP while stdout is not drained, overflowing STDIO_UDP_OUTBOUND_QUEUE.
                let udp_payload = vec![0x5Au8; 1200];
                for _ in 0..900 {
                    let _ = host_udp.send_to(&udp_payload, bridge_udp).await;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;

                // Send a critical TCP control message and close host TCP after flushing it.
                server_tcp
                    .write_all(b"ctrl-priority")
                    .await
                    .expect("write ctrl");
                server_tcp.shutdown().await.expect("shutdown tcp");

                // Drain bridge output: TCP control must arrive without waiting for all 900 UDPs,
                // and must arrive intact before bridge exits.
                let mut tcp_seen = Vec::new();
                let mut udp_before_tcp = 0usize;
                let mut total_udp = 0usize;
                while let Some((ch, payload)) = read_stdio_frame(&mut bridge_to_client)
                    .await
                    .expect("read frame")
                {
                    match ch {
                        StreamChannel::Tcp => tcp_seen.extend_from_slice(&payload),
                        StreamChannel::Udp => {
                            total_udp += 1;
                            if tcp_seen.is_empty() {
                                udp_before_tcp += 1;
                            }
                        }
                    }
                }
                assert_eq!(tcp_seen, b"ctrl-priority");
                // Biased select prioritizes TCP ahead of the queued UDP backlog (only the
                // already-in-flight batch before TCP arrived can precede it).
                assert!(
                    udp_before_tcp <= STDIO_FLUSH_BATCH_LIMIT * 2,
                    "TCP control frame waited behind {udp_before_tcp} UDP frames (total={total_udp})"
                );

                drop(client_to_bridge);
                bridge_task.await.expect("bridge join").expect("bridge ok");
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test]
        #[ignore = "10WH benchmark"]
        async fn bench_10wh_stdio_frame_50k_packets() {
            use std::time::Instant;
            let payload = vec![0xABu8; 1200];
            let n = 50_000usize;

            let (mut r1, mut w1) = tokio::io::duplex(256 * 1024);
            let drain1 = tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let mut total = 0usize;
                while let Ok(k) = r1.read(&mut buf).await {
                    if k == 0 {
                        break;
                    }
                    total += k;
                }
                total
            });
            let t0 = Instant::now();
            for _ in 0..n {
                write_stdio_frame(&mut w1, StreamChannel::Udp, &payload)
                    .await
                    .expect("write");
            }
            drop(w1);
            let bytes1 = drain1.await.expect("drain1");
            let base_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let (mut r2, mut w2) = tokio::io::duplex(256 * 1024);
            let drain2 = tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                let mut total = 0usize;
                while let Ok(k) = r2.read(&mut buf).await {
                    if k == 0 {
                        break;
                    }
                    total += k;
                }
                total
            });
            let t1 = Instant::now();
            let mut batch = Vec::with_capacity(STDIO_FLUSH_BATCH_LIMIT * (5 + payload.len()));
            for i in 0..n {
                append_stdio_frame(&mut batch, StreamChannel::Udp, &payload).expect("append");
                if (i + 1) % STDIO_FLUSH_BATCH_LIMIT == 0 || i + 1 == n {
                    w2.write_all(&batch).await.expect("write batch");
                    w2.flush().await.expect("flush batch");
                    batch.clear();
                }
            }
            drop(w2);
            let bytes2 = drain2.await.expect("drain2");
            let opt_ms = t1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(bytes1, bytes2);
            eprintln!(
                "10WH_BENCH stdio_50k_pkts baseline_ms={base_ms:.2} batched_ms={opt_ms:.2} speedup={:.2}x",
                base_ms / opt_ms
            );
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn ws_bridge_decouples_udp_burst_and_flushes_tcp_before_close() {
            tokio::time::timeout(BOUND, async {
                let gw = gateway().await;
                let tcp = TcpStream::connect(gw.addr).await.expect("dial gateway");
                let (mut ws, _response) = upgrade(tcp, gw.addr, Some(gw.token.as_str()), false)
                    .await
                    .expect("upgrade");
                let (mut host_tcp, _) = gw.host_tcp.accept().await.expect("bridge dials host");

                // Learn the bridge's loopback UDP peer via a single client datagram.
                ws.send(WsMessage::Binary(
                    encode_stream_frame(StreamChannel::Udp, b"hello").into(),
                ))
                .await
                .expect("ws send");
                let mut buf = [0_u8; 64];
                let (n, bridge_udp) = gw.host_udp.recv_from(&mut buf).await.expect("host udp");
                assert_eq!(&buf[..n], b"hello");

                // 1) A burst of 128 loopback UDP datagrams is forwarded cleanly with zero loss.
                let burst_count = 128_u32;
                for seq in 0..burst_count {
                    gw.host_udp
                        .send_to(&seq.to_be_bytes(), bridge_udp)
                        .await
                        .expect("host udp burst");
                }
                let mut udp_received = 0_u32;
                while udp_received < burst_count {
                    match ws.next().await.expect("open").expect("ws frame") {
                        WsMessage::Binary(data) => match decode_stream_frame(&data) {
                            Some((StreamChannel::Udp, payload)) => {
                                assert_eq!(payload, udp_received.to_be_bytes());
                                udp_received += 1;
                            }
                            other => panic!("unexpected frame during UDP burst: {other:?}"),
                        },
                        other => panic!("unexpected ws message: {other:?}"),
                    }
                }
                assert_eq!(udp_received, burst_count);

                // 2) Queue another UDP burst alongside TCP control data and host TCP EOF:
                // TCP control data must flush cleanly and emit a WebSocket Close frame.
                for seq in 0..64_u32 {
                    gw.host_udp
                        .send_to(&seq.to_be_bytes(), bridge_udp)
                        .await
                        .expect("host udp second burst");
                }
                host_tcp
                    .write_all(b"ctrl-ok")
                    .await
                    .expect("host tcp write");
                host_tcp.shutdown().await.expect("host tcp eof");
                drop(host_tcp);

                let mut tcp_received = Vec::new();
                let mut saw_close = false;
                while let Some(item) = ws.next().await {
                    match item.expect("ws frame") {
                        WsMessage::Binary(data) => match decode_stream_frame(&data) {
                            Some((StreamChannel::Tcp, payload)) => {
                                tcp_received.extend_from_slice(payload);
                            }
                            Some((StreamChannel::Udp, payload)) => {
                                assert_eq!(payload.len(), 4);
                            }
                            None => panic!("invalid stream frame"),
                        },
                        WsMessage::Close(_) => {
                            saw_close = true;
                            break;
                        }
                        _ => {}
                    }
                }
                assert_eq!(tcp_received, b"ctrl-ok");
                assert!(
                    saw_close,
                    "host TCP EOF should emit a WebSocket Close frame"
                );
            })
            .await
            .expect("test bounded");
        }

        #[tokio::test]
        async fn loopback_udp_buffer_configuration_leaves_socket_usable() {
            let udp = tokio::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .expect("bind");
            configure_loopback_udp_buffers(&udp);
            let addr = udp.local_addr().expect("local addr");
            udp.send_to(b"ok", addr).await.expect("send");
            let mut buf = [0_u8; 8];
            let (n, _) = udp.recv_from(&mut buf).await.expect("recv");
            assert_eq!(&buf[..n], b"ok");
        }

        struct FakeAgentBackend {
            events: std::sync::Mutex<Vec<ferryx_rd_proto::InputEventType>>,
            clipboard: std::sync::Mutex<String>,
        }

        impl ferryx_rd_app::agent_server::AgentServerBackend for FakeAgentBackend {
            fn send_input_event(&self, event: ferryx_rd_proto::InputEvent) -> Result<(), String> {
                self.events.lock().unwrap().push(event.event_type);
                Ok(())
            }
            fn get_screen_info(&self) -> ferryx_rd_app::agent_input::ScreenInfo {
                ferryx_rd_app::agent_input::ScreenInfo {
                    width: 128,
                    height: 64,
                    scale: 2.0,
                    logical_width: Some(64),
                    logical_height: Some(32),
                    monitors: vec![],
                    connected_host: "fake-host".into(),
                }
            }
            fn get_latest_frame_nv12(&self) -> Option<(u32, u32, Arc<Vec<u8>>)> {
                Some((128, 64, Arc::new(vec![128; 128 * 64 * 3 / 2])))
            }
            fn get_latest_frame_metadata(
                &self,
            ) -> Option<ferryx_rd_app::agent_input::FrameMetadata> {
                Some(ferryx_rd_app::agent_input::FrameMetadata {
                    frame_id: 42,
                    timestamp_ms: 1000,
                    age_ms: 5,
                })
            }
            fn read_clipboard(&self) -> Result<String, String> {
                Ok(self.clipboard.lock().unwrap().clone())
            }
            fn write_clipboard(&self, text: &str) -> Result<(), String> {
                *self.clipboard.lock().unwrap() = text.to_owned();
                Ok(())
            }
        }

        #[tokio::test]
        async fn rd_agent_service_enforces_policy_leases_handoff_and_audit() {
            use ferryx_daemon_protocol::protocol::{
                RdAgentInputAction, RdAgentMouseButton, RdAgentOp, RdAgentScreenshotFormat,
                RdHandoffStatus,
            };

            let dir = tempfile::tempdir().expect("tempdir");
            let host = Arc::new(RemoteDesktopHost::new(Some(dir.path().to_path_buf())));
            let backend = Arc::new(FakeAgentBackend {
                events: std::sync::Mutex::new(Vec::new()),
                clipboard: std::sync::Mutex::new("initial".into()),
            });
            host.agent_service().set_test_backend(Some(backend.clone()));

            let caller_a = agent::RdAgentCaller {
                controller_id: "ctrl-a".into(),
                controller_label: "Agent A".into(),
                source_machine_id: None,
            };
            let caller_b = agent::RdAgentCaller {
                controller_id: "ctrl-b".into(),
                controller_label: "Agent B".into(),
                source_machine_id: None,
            };

            // Default allows agent control and read-only screenshot without lease.
            let shot = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::Screenshot {
                        format: RdAgentScreenshotFormat::Jpeg,
                        quality: Some(80),
                        max_edge: Some(64),
                        crop: None,
                        include_cursor: false,
                    },
                )
                .await
                .expect("screenshot");
            assert_eq!(shot["frameId"], 42);
            assert_eq!(shot["width"], 64);

            // Mutation without lease is refused with RD_DRIVER_REQUIRED.
            let err = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::Action {
                        action: RdAgentInputAction::Click {
                            x: 0.5,
                            y: 0.5,
                            button: RdAgentMouseButton::Left,
                            count: 1,
                            normalized: true,
                        },
                        lease_token: None,
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, "RD_DRIVER_REQUIRED");

            // Claim lease for caller A; caller B gets RD_DRIVER_BUSY.
            let claimed = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::DriverClaim { ttl_secs: Some(30) },
                )
                .await
                .expect("claim");
            let token = claimed["leaseToken"].as_str().unwrap().to_owned();
            let busy = host
                .execute_agent_op(
                    caller_b.clone(),
                    RdAgentOp::DriverClaim { ttl_secs: Some(30) },
                )
                .await
                .unwrap_err();
            assert_eq!(busy.code, "RD_DRIVER_BUSY");

            // Request help triggers handoff, blocking mutations with RD_HANDOFF_ACTIVE.
            let handoff = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::RequestHelp {
                        reason: "2FA prompt".into(),
                        lease_token: Some(token.clone()),
                    },
                )
                .await
                .expect("request help");
            assert_eq!(handoff["handoff"]["status"], "pending");
            let blocked = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::ClipboardWrite {
                        text: "secret-never-logged".into(),
                        lease_token: Some(token.clone()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(blocked.code, "RD_HANDOFF_ACTIVE");

            // Resolving handoff restores control.
            let (resolved, _) = host
                .resolve_handoff(None, Some("completed"), "owner")
                .expect("resolve");
            assert_eq!(resolved.status, RdHandoffStatus::Completed);

            // When allowInput=false, read-only screenshot still works while click is RD_INPUT_DISABLED.
            host.set_with_agent(true, false, true, true, Some(true))
                .expect("disable input");
            assert!(host
                .execute_agent_op(caller_a.clone(), RdAgentOp::ScreenInfo)
                .await
                .is_ok());
            let input_off = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::Action {
                        action: RdAgentInputAction::Click {
                            x: 0.5,
                            y: 0.5,
                            button: RdAgentMouseButton::Left,
                            count: 1,
                            normalized: true,
                        },
                        lease_token: Some(token.clone()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(input_off.code, "RD_INPUT_DISABLED");

            // Turning allowAgentControl off kicks lease and returns RD_AGENT_DISABLED.
            host.set_with_agent(true, true, true, true, Some(false))
                .expect("disable agent");
            assert!(host.state().agent_lease.is_none());
            let disabled = host
                .execute_agent_op(caller_a.clone(), RdAgentOp::ScreenInfo)
                .await
                .unwrap_err();
            assert_eq!(disabled.code, "RD_AGENT_DISABLED");

            // Audit log records ops and never leaks clipboard/typed payloads.
            let entries = host.agent_service().audit_entries();
            assert!(!entries.is_empty());
            let serialized = serde_json::to_string(&entries).unwrap();
            assert!(!serialized.contains("secret-never-logged"));
        }

        #[tokio::test]
        async fn rd_agent_service_blocks_policy_and_lease_bypasses_and_emits_error_envelope() {
            use ferryx_daemon_protocol::protocol::{RdAgentInputAction, RdAgentOp};

            let dir = tempfile::tempdir().expect("tempdir");
            let host = Arc::new(RemoteDesktopHost::new(Some(dir.path().to_path_buf())));
            let backend = Arc::new(FakeAgentBackend {
                events: std::sync::Mutex::new(Vec::new()),
                clipboard: std::sync::Mutex::new("initial".into()),
            });
            host.agent_service().set_test_backend(Some(backend.clone()));

            let caller_a = agent::RdAgentCaller {
                controller_id: "ctrl-a".into(),
                controller_label: "Agent A".into(),
                source_machine_id: None,
            };
            let caller_b = agent::RdAgentCaller {
                controller_id: "ctrl-b".into(),
                controller_label: "Agent B".into(),
                source_machine_id: None,
            };
            let remote_caller = agent::RdAgentCaller {
                controller_id: "ctrl-remote".into(),
                controller_label: "Remote Agent".into(),
                source_machine_id: Some("machine-remote".into()),
            };

            let claimed = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::DriverClaim { ttl_secs: Some(30) },
                )
                .await
                .expect("claim");
            let token = claimed["leaseToken"].as_str().unwrap().to_owned();

            // Unleased third party cannot disrupt active driver with Disconnect, ReleaseAll, or RequestHelp.
            for disruptive in [
                RdAgentOp::Disconnect,
                RdAgentOp::ReleaseAll { lease_token: None },
                RdAgentOp::RequestHelp {
                    reason: "hijack".into(),
                    lease_token: None,
                },
            ] {
                let err = host
                    .execute_agent_op(caller_b.clone(), disruptive)
                    .await
                    .unwrap_err();
                assert_eq!(err.code, "RD_DRIVER_BUSY");
            }

            // SwitchDisplay requires allowInput == true.
            host.set_with_agent(true, false, true, true, Some(true))
                .expect("disable input");
            let switch_err = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::SwitchDisplay {
                        display_index: 1,
                        lease_token: Some(token.clone()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(switch_err.code, "RD_INPUT_DISABLED");

            // TypeText paste_mode requires allowClipboard == true.
            host.set_with_agent(true, true, false, true, Some(true))
                .expect("disable clipboard");
            let paste_err = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::Action {
                        action: RdAgentInputAction::TypeText {
                            text: "paste me".into(),
                            delay_ms: 0,
                            paste_mode: true,
                        },
                        lease_token: Some(token.clone()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(paste_err.code, "RD_CLIPBOARD_DISABLED");

            // Handoff cannot be self-resolved by requester or resolved over remote agent route.
            host.set_with_agent(true, true, true, true, Some(true))
                .expect("enable all");
            host.execute_agent_op(
                caller_a.clone(),
                RdAgentOp::RequestHelp {
                    reason: "keychain".into(),
                    lease_token: Some(token.clone()),
                },
            )
            .await
            .expect("request help");
            let self_done = host
                .execute_agent_op(
                    caller_a.clone(),
                    RdAgentOp::DoneHandoff {
                        outcome: Some("completed".into()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(self_done.code, "RD_HANDOFF_ACTIVE");
            let remote_done = host
                .execute_agent_op(
                    remote_caller,
                    RdAgentOp::DoneHandoff {
                        outcome: Some("completed".into()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(remote_done.code, "RD_HANDOFF_ACTIVE");

            // DoneHandoff respects allow_agent_control == false.
            host.set_with_agent(true, true, true, true, Some(false))
                .expect("disable agent");
            let disabled_done = host
                .execute_agent_op(
                    caller_b.clone(),
                    RdAgentOp::DoneHandoff {
                        outcome: Some("completed".into()),
                    },
                )
                .await
                .unwrap_err();
            assert_eq!(disabled_done.code, "RD_AGENT_DISABLED");

            // rd_agent_error_response emits a valid ErrorEnvelope for paired-host MachineClient.
            let resp = rd_agent_error_response(RdError::new(
                "RD_DRIVER_BUSY",
                "another controller holds the lease",
            ));
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .expect("read body");
            let envelope: ferryx_remote_core::machine_error::ErrorEnvelope =
                serde_json::from_slice(&body).expect("valid ErrorEnvelope");
            assert_eq!(envelope.error.code, "RD_DRIVER_BUSY");
            assert!(envelope.error.retryable);
            assert!(envelope.error.details.is_empty());

            // kick_sync still sends Reset even when warm session is active.
            host.set_with_agent(true, true, true, true, Some(true))
                .expect("re-enable");
            let _ = host.resolve_handoff(None, Some("completed"), "owner");
            host.execute_agent_op(caller_a.clone(), RdAgentOp::ScreenInfo)
                .await
                .expect("warm backend");
            backend.events.lock().unwrap().clear();
            host.agent_service().kick_sync();
            assert!(backend
                .events
                .lock()
                .unwrap()
                .contains(&ferryx_rd_proto::InputEventType::Reset));
        }

        /// Accepts `capacity` input events, then fails.
        struct LimitedAgentBackend {
            capacity: std::sync::Mutex<usize>,
        }

        impl ferryx_rd_app::agent_server::AgentServerBackend for LimitedAgentBackend {
            fn send_input_event(&self, _event: ferryx_rd_proto::InputEvent) -> Result<(), String> {
                let mut capacity = self.capacity.lock().unwrap();
                *capacity = capacity
                    .checked_sub(1)
                    .ok_or("scripted transmission failure")?;
                Ok(())
            }
            fn get_screen_info(&self) -> ferryx_rd_app::agent_input::ScreenInfo {
                ferryx_rd_app::agent_input::ScreenInfo {
                    width: 128,
                    height: 64,
                    scale: 1.0,
                    logical_width: None,
                    logical_height: None,
                    monitors: vec![],
                    connected_host: "fake-host".into(),
                }
            }
            fn get_latest_frame_nv12(&self) -> Option<(u32, u32, Arc<Vec<u8>>)> {
                None
            }
        }

        #[tokio::test]
        async fn rd_agent_input_failures_keep_reason_next_and_applied() {
            use ferryx_daemon_protocol::protocol::{RdAgentInputAction, RdAgentOp};

            let dir = tempfile::tempdir().expect("tempdir");
            let host = Arc::new(RemoteDesktopHost::new(Some(dir.path().to_path_buf())));
            host.agent_service()
                .set_test_backend(Some(Arc::new(LimitedAgentBackend {
                    capacity: std::sync::Mutex::new(4),
                })));
            let caller = agent::RdAgentCaller {
                controller_id: "ctrl-a".into(),
                controller_label: "Agent A".into(),
                source_machine_id: None,
            };
            let claimed = host
                .execute_agent_op(
                    caller.clone(),
                    RdAgentOp::DriverClaim { ttl_secs: Some(30) },
                )
                .await
                .expect("claim");
            let token = claimed["leaseToken"].as_str().unwrap().to_owned();
            let type_text = |text: String| {
                host.execute_agent_op(
                    caller.clone(),
                    RdAgentOp::Action {
                        action: RdAgentInputAction::TypeText {
                            text,
                            delay_ms: 0,
                            paste_mode: false,
                        },
                        lease_token: Some(token.clone()),
                    },
                )
            };

            let refused = type_text("a".repeat(2049)).await.unwrap_err();
            assert_eq!(refused.code, "INVALID_REQUEST");
            let details = refused.details.expect("structured refusal");
            assert_eq!(details["reason"], "action_too_large");
            assert!(!details.contains_key("applied"));

            // Two key events per character: 4 accepted events typed "ab".
            let failed = type_text("abc".into()).await.unwrap_err();
            assert_eq!(failed.code, "RD_INPUT_FAILED");
            let expected = serde_json::json!({
                "reason": "backend_error",
                "next": [
                    "rd_release_all",
                    "rd_get_screen_info",
                    "rd_type_text {\"text\":\"<the same text from character 2 (0-based) on>\"}",
                ],
                "applied": 4,
            });
            assert_eq!(serde_json::json!(failed.details), expected);

            let resp = rd_agent_error_response(failed);
            let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
                .await
                .expect("read body");
            let envelope: ferryx_remote_core::machine_error::ErrorEnvelope =
                serde_json::from_slice(&body).expect("valid ErrorEnvelope");
            assert_eq!(serde_json::json!(envelope.error.details), expected);
        }
    }
}
