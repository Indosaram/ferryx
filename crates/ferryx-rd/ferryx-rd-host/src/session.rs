use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::guests::{self, GuestCommand, GuestRegistry, GuestSession, Handover, PendingRequest};
use crate::mic_hub::{MicGuest, MicMixerHub};
use ferryx_rd_net::{
    BootstrapLockout, DatagramCipher, Direction, PskIdentity, TlsPskError, TlsPskServer,
    BOOTSTRAP_IDENTITY, PAIRING_IDENTITY_PREFIX,
};
use ferryx_rd_proto::CursorShape;
use ferryx_rd_proto::{
    AudioFragmentHeader, BitrateAdjust, Capabilities, ControlMessage, CursorUpdate,
    DisplayModeList, DisplayModeResult, DisplayModeStatus, FrameHeader, Handshake, HostDisplay,
    HostDisplayList, HostPolicy, InputAckMessage, InputEvent, PacketHeader, PacketType,
    PairingGrant, PairingReject, PairingRejectReason, PairingRequest, StreamCodecPreference,
    StreamConfiguration, StreamConfigurationErrorCode, StreamConfigurationReject,
    StreamConfigurationResponse, StreamOptionsActive, WireCodec, MAX_AUDIO_FRAGMENT_BYTES,
    MAX_DISPLAY_MODES, MAX_DISPLAY_MODE_MESSAGE_BYTES, MAX_HOST_DISPLAY_NAME_BYTES,
    MAX_VIDEO_CHUNK_BYTES, PROTOCOL_VERSION,
};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use ferryx_rd_proto::{
    ClipboardSyncDirection, ClipboardSyncOrigin, ClipboardSyncUpdate, ClipboardTextChunk,
    MAX_CLIPBOARD_TEXT_BYTES, MAX_CLIPBOARD_TEXT_CHUNK_BYTES, MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES,
};
use ferryx_rd_proto::{
    ControlOwnerChanged, DirectPathSwitch, GuestPermissions, PairingTrust, PairingTrustGrant,
    SecureAttentionResponse, SessionEndReason, SessionEnded,
};
use openssl::base64;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::display_mode::{DisplayModeError, DisplayModeRegistry, UnsupportedBackend};
use uuid::Uuid;

#[cfg(target_os = "macos")]
use crate::audio_stall;
#[cfg(target_os = "linux")]
use crate::capture_linux::{CaptureConfig as LinuxCaptureConfig, LinuxCapture};
#[cfg(target_os = "macos")]
use crate::capture_macos::{CaptureConfig, CaptureEvent, CaptureFrame, ScreenCapture};
#[cfg(target_os = "windows")]
use crate::capture_windows::{CaptureError, WindowsCapture};
#[cfg(target_os = "linux")]
use crate::encode_linux::{
    EncoderConfig as LinuxEncoderConfig, LinuxVideoEncoder, VideoCodec as LinuxVideoCodec,
};
#[cfg(target_os = "macos")]
use crate::encode_vt::{EncoderConfig, EncoderOptions, InputKind, VideoToolboxEncoder, VtCodec};
#[cfg(target_os = "windows")]
use crate::encode_windows::{EncoderConfig, MediaFoundationEncoder, VideoCodec};
#[cfg(target_os = "linux")]
use crate::inject_linux::LinuxInputInjector;
#[cfg(target_os = "macos")]
use crate::inject_macos::InputInjector;
#[cfg(target_os = "windows")]
use crate::inject_windows::WindowsInputInjector;
#[cfg(target_os = "windows")]
use crate::windows_logic::TargetDisplay;

pub const DEFAULT_TCP_PORT: u16 = 19_730;
pub const DEFAULT_UDP_PORT: u16 = 19_731;
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);
pub const SESSION_STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on how long session teardown waits for the UDP sender thread to
/// exit before closing the session without it.
pub const SENDER_JOIN_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_CONCURRENT_CONNECTIONS: usize = 16;
pub const PAIRING_WINDOW: Duration = Duration::from_secs(300);
/// Audio capture is on for every platform constructor. A host whose audio device
/// is missing still streams video: the failure is reported to the guest and the
/// session keeps running. The standalone CLI's `--no-audio` opts out.
pub const DEFAULT_HOST_CAPTURE_AUDIO: bool = true;
/// The shared codec remains available through both legacy host paths.
///
/// ```
/// let stats = ferryx_rd_host::TimestampStats {
///     frame_id: 7,
///     capture_us: 10,
///     encode_start_us: 20,
///     encode_end_us: 30,
///     send_us: 40,
/// };
/// let session_stats: ferryx_rd_host::session::TimestampStats = stats;
/// let shared_stats: ferryx_rd_proto::TimestampStats = session_stats;
/// let encode: fn(ferryx_rd_host::TimestampStats) -> Vec<u8> =
///     ferryx_rd_host::session::TimestampStats::encode;
/// let decode: fn(&[u8]) -> Option<ferryx_rd_host::TimestampStats> =
///     ferryx_rd_host::session::TimestampStats::decode;
/// let bytes = encode(shared_stats);
/// assert_eq!(bytes.len(), 42);
/// assert_eq!(ferryx_rd_host::TimestampStats::SIZE, 42);
/// assert_eq!(&bytes[..6], ferryx_rd_host::session::TIMESTAMP_STATS_MAGIC);
/// assert_eq!(ferryx_rd_host::session::TIMESTAMP_STATS_MAGIC, b"ERDTS1");
/// assert_eq!(decode(&bytes), Some(stats));
/// ```
pub use ferryx_rd_proto::{TimestampStats, TIMESTAMP_STATS_MAGIC};
const SWIFT_REFERENCE_DATE_OFFSET: f64 = 978_307_200.0;

/// Process-lifetime stream-server counters, read by the session worker's
/// recycle watchdog: a worker spawned during desktop churn can accept TCP
/// forever while no TLS handshake ever completes, wedging the logon screen.
pub static SERVER_ACCEPTS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static SERVER_TLS_SUCCESSES: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);
pub static SERVER_LOOP_ITERATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Longest an idle accept loop waits for a connection before it re-reads its stop flag on its
/// own. [`stop_server`] makes a stop take effect at once; this bound covers a flag raised without
/// that wake, and keeps [`SERVER_LOOP_ITERATIONS`] moving well inside the standalone host's 30 s
/// stalled-accept-loop limit (`standalone.rs`). An idle host therefore wakes once per interval
/// instead of polling `accept`.
const ACCEPT_IDLE_RECHECK: Duration = Duration::from_secs(10);

/// Blocks until `listener` has a connection to accept or `timeout` has passed.
#[cfg(unix)]
fn wait_for_connection(listener: &TcpListener, timeout: Duration) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `fd` is one valid pollfd that outlives the call.
    if unsafe { libc::poll(&mut fd, 1, millis) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    Ok(())
}

/// Blocks until `listener` has a connection to accept or `timeout` has passed.
#[cfg(target_os = "windows")]
fn wait_for_connection(listener: &TcpListener, timeout: Duration) -> io::Result<()> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, SOCKET, WSAPOLLFD};
    let mut fd = WSAPOLLFD {
        fd: SOCKET(listener.as_raw_socket() as usize),
        events: POLLRDNORM,
        revents: Default::default(),
    };
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
    // SAFETY: `fd` is one valid WSAPOLLFD that outlives the call.
    if unsafe { WSAPoll(&mut fd, 1, millis) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Without a readiness wait here the accept loop keeps its short poll.
#[cfg(not(any(unix, target_os = "windows")))]
fn wait_for_connection(_listener: &TcpListener, _timeout: Duration) -> io::Result<()> {
    thread::sleep(Duration::from_millis(100));
    Ok(())
}

/// Stops a [`HostServer::serve_with_stop`] loop whose listener is bound to `addr`: raises `stop`,
/// then connects once so a loop waiting for a connection sees the flag now rather than at its
/// next [`ACCEPT_IDLE_RECHECK`].
pub fn stop_server(stop: &AtomicBool, addr: SocketAddr) {
    stop.store(true, Ordering::SeqCst);
    let target = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, addr.port()))
        }
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port()))
        }
        _ => addr,
    };
    if let Err(error) = TcpStream::connect_timeout(&target, Duration::from_secs(1)) {
        debug!(%target, %error, "server: stop wake failed; the accept loop sees the flag at its next recheck");
    }
}

/// Pure session activity watch used by the watchdog thread to detect stalled
/// sessions. It does not hold sockets or streams, making it trivially unit-testable.
pub(crate) struct SessionWatch {
    origin: Instant,
    progress_ms: AtomicU64,
    timeout: Duration,
    aborted: AtomicBool,
}

impl SessionWatch {
    pub(crate) fn new(timeout: Duration) -> Self {
        let origin = Instant::now();
        Self {
            origin,
            progress_ms: AtomicU64::new(0),
            timeout,
            aborted: AtomicBool::new(false),
        }
    }

    pub(crate) fn tick(&self, now: Instant) {
        let elapsed_ms = now.saturating_duration_since(self.origin).as_millis() as u64;
        self.progress_ms.store(elapsed_ms, Ordering::Relaxed);
    }

    pub(crate) fn idle(&self, now: Instant) -> Duration {
        let now_ms = now.saturating_duration_since(self.origin).as_millis() as u64;
        let last_ms = self.progress_ms.load(Ordering::Relaxed);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    pub(crate) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Relaxed)
    }

    pub(crate) fn abort(&self) {
        self.aborted.store(true, Ordering::Relaxed);
    }

    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }
}

/// Pure decision predicate for the session stall watchdog.
pub(crate) fn watchdog_should_abort(finished: bool, idle: Duration, timeout: Duration) -> bool {
    !finished && idle >= timeout
}

/// Waits for a worker that is expected to exit promptly, without letting a
/// wedged worker hold session teardown open forever.
///
/// Returns `false` when the deadline expires; the caller closes the session
/// anyway, leaving that one worker detached rather than hanging the daemon.
fn join_with_deadline<T>(handle: thread::JoinHandle<T>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    handle.join().is_ok()
}

struct ConnectionPermit(Arc<AtomicUsize>);

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct FinishedGuard(Arc<AtomicBool>);

impl Drop for FinishedGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
#[path = "host_trace.rs"]
pub(crate) mod host_trace;

#[cfg(any(target_os = "windows", test))]
pub(crate) fn capture_failure_from_label(label: &str) -> crate::windows_session::CaptureFailure {
    use crate::windows_session::CaptureFailure;

    match label {
        "access_lost" => CaptureFailure::AccessLost,
        "access_denied" => CaptureFailure::AccessDenied,
        "refresh_failure" => CaptureFailure::RefreshFailure,
        _ => CaptureFailure::Other,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingRecord {
    pub id: String,
    pub name: String,
    pub key: [u8; 32],
    pub added_at_unix_ms: u64,
}

#[derive(Debug, Clone)]
pub struct PairingStore {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiskPairingRecord {
    id: String,
    name: String,
    key: String,
    #[serde(
        default,
        alias = "addedAt",
        alias = "added_at",
        alias = "added_at_unix_ms",
        alias = "addedAtUnixMs"
    )]
    added_at: f64,
}

impl PairingStore {
    pub fn authorization(
        &self,
        id: &str,
    ) -> Result<(PairingTrust, Option<GuestPermissions>), SessionError> {
        let _guard = self.lock.lock().expect("pairing store lock poisoned");
        let records = self.read_grants()?;
        let Some((trust, permissions)) = records.get(id) else {
            return Ok((PairingTrust::Owner, None));
        };
        Ok((
            PairingTrust::decode(trust)?,
            permissions.map(|p| GuestPermissions {
                keyboard: p[0],
                mouse: p[1],
                gamepad: p[2],
                clipboard: p[3],
                audio: p[4],
            }),
        ))
    }

    fn read_grants(&self) -> Result<HostGrants, SessionError> {
        match fs::read(self.path.with_extension("grants.json")) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| SessionError::Store(e.to_string()))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Default::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn set_authorization(
        &self,
        id: &str,
        trust: PairingTrust,
        permissions: Option<GuestPermissions>,
    ) -> Result<(), SessionError> {
        let _guard = self.lock.lock().expect("pairing store lock poisoned");
        let mut records = self.read_grants()?;
        records.insert(
            id.to_owned(),
            (
                trust.encode()?,
                permissions.map(|p| [p.keyboard, p.mouse, p.gamepad, p.clipboard, p.audio]),
            ),
        );
        self.write_grants_unlocked(&records)
    }

    fn write_grants_unlocked(&self, records: &HostGrants) -> Result<(), SessionError> {
        let path = self.path.with_extension("grants.json");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = path.with_extension("tmp");
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        use std::io::Write;
        let mut file = options.open(&temporary)?;
        file.write_all(
            &serde_json::to_vec(records).map_err(|e| SessionError::Store(e.to_string()))?,
        )?;
        file.sync_all()?;
        fs::rename(temporary, path)?;
        Ok(())
    }

    pub fn default_path() -> Result<PathBuf, SessionError> {
        let directory = dirs::data_dir()
            .ok_or_else(|| SessionError::Store("Application Support is unavailable".into()))?
            .join("MahoRD");
        Ok(directory.join("host-authorizations.json"))
    }

    pub fn host_default() -> Result<Self, SessionError> {
        Ok(Self::new(Self::default_path()?))
    }

    pub fn service_default_path(program_data: &str) -> PathBuf {
        crate::windows_session::service_store_path(program_data)
    }

    #[cfg(target_os = "windows")]
    pub fn service_default() -> Self {
        let program_data =
            std::env::var("PROGRAMDATA").unwrap_or_else(|_| r"C:\ProgramData".into());
        Self::new(Self::service_default_path(&program_data))
    }

    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load_all(&self) -> Result<Vec<PairingRecord>, SessionError> {
        let _guard = self.lock.lock().expect("pairing store lock poisoned");
        self.load_all_unlocked()
    }

    pub fn load(&self, id: &str) -> Result<Option<PairingRecord>, SessionError> {
        Ok(self.load_all()?.into_iter().find(|record| record.id == id))
    }

    pub fn save(&self, record: PairingRecord) -> Result<(), SessionError> {
        let _guard = self.lock.lock().expect("pairing store lock poisoned");
        let mut records = self.load_all_unlocked()?;
        records.retain(|existing| existing.id != record.id);
        records.push(record);
        self.write_unlocked(&records)
    }

    pub fn revoke(&self, id: &str) -> Result<bool, SessionError> {
        let _guard = self.lock.lock().expect("pairing store lock poisoned");
        let mut records = self.load_all_unlocked()?;
        let original_len = records.len();
        records.retain(|record| record.id != id);
        let removed = records.len() != original_len;
        if removed {
            self.write_unlocked(&records)?;
        }
        // Drop the authorization alongside the key so no stale grant outlives
        // the pairing (and a leftover grant without a key is cleaned up too).
        let mut grants = self.read_grants()?;
        if grants.remove(id).is_some() {
            self.write_grants_unlocked(&grants)?;
        }
        Ok(removed)
    }

    fn load_all_unlocked(&self) -> Result<Vec<PairingRecord>, SessionError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(SessionError::Io(error)),
        };
        let disk: Vec<DiskPairingRecord> = serde_json::from_slice(&bytes)
            .map_err(|error| SessionError::Store(error.to_string()))?;
        disk.into_iter()
            .map(|record| {
                let key = base64::decode_block(&record.key)
                    .map_err(|error| SessionError::Store(error.to_string()))?;
                let key: [u8; 32] = key
                    .try_into()
                    .map_err(|_| SessionError::Store("pairing key is not 32 bytes".into()))?;
                let unix_seconds = record.added_at + SWIFT_REFERENCE_DATE_OFFSET;
                Ok(PairingRecord {
                    id: record.id,
                    name: record.name,
                    key,
                    added_at_unix_ms: (unix_seconds.max(0.0) * 1_000.0).round() as u64,
                })
            })
            .collect()
    }

    fn write_unlocked(&self, records: &[PairingRecord]) -> Result<(), SessionError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let disk = records
            .iter()
            .map(|record| DiskPairingRecord {
                id: record.id.clone(),
                name: record.name.clone(),
                key: base64::encode_block(&record.key),
                added_at: record.added_at_unix_ms as f64 / 1_000.0 - SWIFT_REFERENCE_DATE_OFFSET,
            })
            .collect::<Vec<_>>();
        let bytes =
            serde_json::to_vec(&disk).map_err(|error| SessionError::Store(error.to_string()))?;
        let temporary = self.path.with_extension("json.tmp");
        let mut options = OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&temporary, &self.path)?;
        #[cfg(unix)]
        {
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

pub fn random_pin() -> String {
    let mut rng = rand::rng();
    let mut bytes = [0_u8; 8];
    rng.fill_bytes(&mut bytes);
    let value = u64::from_le_bytes(bytes) % 100_000_000;
    format!("{value:08}")
}

type HostGrants = std::collections::BTreeMap<String, (Vec<u8>, Option<[bool; 5]>)>;

pub struct ConsentPrompt {
    pub client_name: String,
    response: SyncSender<Option<PairingTrust>>,
}

impl ConsentPrompt {
    pub fn approve(self) {
        self.approve_as(PairingTrust::Owner);
    }

    pub fn approve_as(self, trust: PairingTrust) {
        let _ = self.response.try_send(Some(trust));
    }

    pub fn reject(self) {
        let _ = self.response.try_send(None);
    }

    pub fn respond(self, approved: bool) {
        if approved {
            self.approve_as(PairingTrust::Owner);
        } else {
            self.reject();
        }
    }
}

/// Default UDP payload budget for standalone LAN/Tailscale sessions.
///
/// 1200 bytes keeps every datagram inside the 1280-byte IPv6 minimum MTU after
/// the 40-byte IPv6 header and 8-byte UDP header, with headroom for tunnel
/// encapsulation.
pub const DEFAULT_MAX_UDP_PAYLOAD_BYTES: usize = 1200;

/// Smallest accepted UDP payload budget. 512 bytes still leaves a nonempty
/// plaintext payload after the encrypted envelope and every media header.
pub const MIN_MAX_UDP_PAYLOAD_BYTES: usize = 512;

/// Largest accepted UDP payload budget, matching the 1400-byte wire ceiling.
pub const MAX_MAX_UDP_PAYLOAD_BYTES: usize = 1400;

/// Payload budget for QUIC datagram tunnels: 1280-byte QUIC datagram limit
/// minus encapsulation headroom, so the tunneled datagram never fragments.
pub const QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES: usize = 1120;

#[derive(Clone)]
pub struct HostConfig {
    pub tcp_addr: SocketAddr,
    pub udp_addr: SocketAddr,
    pub bootstrap_pin: Option<String>,
    pub pairing_window: Duration,
    pub pairing_store: PairingStore,
    pub host_name: String,
    pub display: DisplayInfo,
    pub frames_per_second: u32,
    pub bitrate: u32,
    pub capture_audio: bool,
    pub consent_sender: Option<mpsc::Sender<ConsentPrompt>>,
    /// Linux only: which output to capture. `None` picks the first output,
    /// which on Hyprland is frequently a headless output that never commits.
    pub output_name: Option<String>,
    pub allow_input: Arc<AtomicBool>,
    pub allow_clipboard: Arc<AtomicBool>,
    /// Whether guests may talk into this host's virtual microphone. Off by
    /// default; separate from `GuestPermissions::audio`, which governs playback.
    pub allow_microphone: Arc<AtomicBool>,
    /// Maximum UDP payload (before the encrypted envelope) this host may emit.
    /// Every sender chunk, fragment and pacing figure derives from it.
    /// Standalone LAN/Tailscale defaults to [`DEFAULT_MAX_UDP_PAYLOAD_BYTES`];
    /// embedders tunnelling the media through QUIC set
    /// [`QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES`].
    pub max_udp_payload_bytes: usize,
}

impl HostConfig {
    /// Clamped payload budget the sender packetizer and pacing math use.
    pub fn effective_max_udp_payload_bytes(&self) -> usize {
        self.max_udp_payload_bytes
            .clamp(MIN_MAX_UDP_PAYLOAD_BYTES, MAX_MAX_UDP_PAYLOAD_BYTES)
    }

    pub fn host_policy(&self) -> HostPolicy {
        HostPolicy {
            allow_input: self.allow_input.load(Ordering::SeqCst),
            allow_clipboard: self.allow_clipboard.load(Ordering::SeqCst),
        }
    }

    #[cfg(target_os = "macos")]
    pub fn macos_default(
        bootstrap_pin: Option<String>,
        pairing_store: PairingStore,
    ) -> Result<Self, SessionError> {
        ScreenCapture::host_capture_health()?;
        let display = match ScreenCapture::display_info() {
            Ok(display) => display,
            Err(crate::capture_macos::CaptureError::NoDisplay) => {
                let _ = crate::sleep_inhibit::wake_display();
                match ScreenCapture::display_info() {
                    Ok(display) => display,
                    Err(crate::capture_macos::CaptureError::NoDisplay)
                        if crate::virtual_display_macos::is_available() =>
                    {
                        DisplayInfo {
                            desktop_x: 0,
                            desktop_y: 0,
                            logical_width: crate::virtual_display_macos::DEFAULT_VIRTUAL_WIDTH,
                            logical_height: crate::virtual_display_macos::DEFAULT_VIRTUAL_HEIGHT,
                            pixel_width: crate::virtual_display_macos::DEFAULT_VIRTUAL_WIDTH,
                            pixel_height: crate::virtual_display_macos::DEFAULT_VIRTUAL_HEIGHT,
                            scale_factor_milli: 1_000,
                        }
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            tcp_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_TCP_PORT)),
            udp_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_UDP_PORT)),
            bootstrap_pin,
            pairing_window: PAIRING_WINDOW,
            pairing_store,
            host_name: hostname::get()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            display,
            frames_per_second: 60,
            bitrate: 100_000_000,
            capture_audio: DEFAULT_HOST_CAPTURE_AUDIO,
            output_name: None,
            consent_sender: None,
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(true)),
            allow_microphone: Arc::new(AtomicBool::new(false)),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        })
    }

    #[cfg(target_os = "windows")]
    pub fn windows_default(
        bootstrap_pin: Option<String>,
        pairing_store: PairingStore,
    ) -> Result<Self, SessionError> {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::UI::HiDpi::{
                SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            };
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        }
        let meta = crate::capture_windows::WindowsCapture::primary_output_metadata()
            .map_err(|error| SessionError::Io(io::Error::other(error.to_string())))?;
        Ok(Self {
            tcp_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_TCP_PORT)),
            udp_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_UDP_PORT)),
            bootstrap_pin,
            pairing_window: PAIRING_WINDOW,
            pairing_store,
            host_name: hostname::get()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            display: DisplayInfo {
                desktop_x: meta.desktop_x,
                desktop_y: meta.desktop_y,
                logical_width: meta.logical_width,
                logical_height: meta.logical_height,
                pixel_width: meta.pixel_width,
                pixel_height: meta.pixel_height,
                scale_factor_milli: meta.scale_factor_milli,
            },
            frames_per_second: 60,
            bitrate: WINDOWS_DEFAULT_BITRATE,
            capture_audio: DEFAULT_HOST_CAPTURE_AUDIO,
            output_name: None,
            consent_sender: None,
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(true)),
            allow_microphone: Arc::new(AtomicBool::new(false)),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn linux_probe_capable() -> bool {
        let probe_output = reprobe_output_if_missing(None, probe_hyprland_monitors().as_ref());
        let config = LinuxCaptureConfig {
            output_name: probe_output,
            ..LinuxCaptureConfig::default()
        };
        LinuxCapture::probe_output(config).is_ok()
            || crate::capture_linux_x11::is_x11_or_xvfb_capable()
    }

    #[cfg(target_os = "linux")]
    pub fn linux_default(
        bootstrap_pin: Option<String>,
        pairing_store: PairingStore,
        output_name: Option<String>,
    ) -> Result<Self, SessionError> {
        // A pinned output the compositor no longer advertises must not stop the daemon
        // from starting. The dimension probe follows the same fallback the per-session
        // media path uses, while the configured pin is preserved so the pinned output is
        // preferred again as soon as it returns.
        let probe_output =
            reprobe_output_if_missing(output_name.as_deref(), probe_hyprland_monitors().as_ref());
        let config = LinuxCaptureConfig {
            output_name: probe_output,
            ..LinuxCaptureConfig::default()
        };
        let (pixel_width, pixel_height, scale_factor_milli) =
            match LinuxCapture::probe_output(config) {
                Ok(output) => (
                    output.pixel_width,
                    output.pixel_height,
                    (output.scale.max(1) as u32) * 1_000,
                ),
                Err(wayland_err) => match crate::capture_linux_x11::probe_display() {
                    Ok((w, h)) => (w, h, 1_000),
                    Err(x11_err) => {
                        return Err(SessionError::Io(io::Error::other(format!(
                            "{wayland_err}; X11/Xvfb fallback unavailable: {x11_err}"
                        ))));
                    }
                },
            };
        let display = DisplayInfo {
            desktop_x: 0,
            desktop_y: 0,
            logical_width: pixel_width,
            logical_height: pixel_height,
            pixel_width,
            pixel_height,
            scale_factor_milli,
        };
        Ok(Self {
            tcp_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_TCP_PORT)),
            udp_addr: SocketAddr::from(([0, 0, 0, 0], DEFAULT_UDP_PORT)),
            bootstrap_pin,
            pairing_window: PAIRING_WINDOW,
            pairing_store,
            host_name: hostname::get()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            display,
            frames_per_second: 60,
            bitrate: LINUX_DEFAULT_BITRATE,
            capture_audio: DEFAULT_HOST_CAPTURE_AUDIO,
            output_name,
            consent_sender: None,
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(true)),
            allow_microphone: Arc::new(AtomicBool::new(false)),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    PreAuth,
    PairingGranted,
    Authenticated,
    Closed,
}

impl SessionState {
    pub fn allows(self, packet_type: PacketType) -> bool {
        match self {
            Self::PreAuth => matches!(
                packet_type,
                PacketType::PairingRequest | PacketType::Handshake
            ),
            Self::PairingGranted => matches!(packet_type, PacketType::Handshake),
            Self::Authenticated => {
                matches!(
                    packet_type,
                    PacketType::InputEvent
                        | PacketType::InputBatch
                        | PacketType::Control
                        | PacketType::MicFrame
                )
            }
            Self::Closed => false,
        }
    }
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("TLS-PSK failed: {0}")]
    Tls(#[from] TlsPskError),
    #[error("protocol codec failed: {0}")]
    Codec(#[from] ferryx_rd_proto::CodecError),
    #[error("UDP cipher failed: {0}")]
    Cipher(#[from] ferryx_rd_net::DatagramError),
    #[cfg(target_os = "macos")]
    #[error("capture failed: {0}")]
    Capture(#[from] crate::capture_macos::CaptureError),
    #[cfg(target_os = "macos")]
    #[error("encoder failed: {0}")]
    Encode(#[from] crate::encode_vt::EncodeError),
    #[error("pairing store failed: {0}")]
    Store(String),
    #[error("invalid bootstrap PIN")]
    InvalidPin,
    #[error("pairing consent is unavailable")]
    ConsentUnavailable,
    #[error("pairing consent timed out")]
    ConsentTimeout,
    #[error("peer is not authenticated")]
    PreAuth,
    #[error("session is already authenticated")]
    AlreadyAuthenticated,
    #[error("handshake pairing ID does not match the TLS identity")]
    IdentityMismatch,
    #[error("unknown pairing ID")]
    UnknownPairing,
    #[error("a share's pairing works only through the relay")]
    ShareRequiresRelay,
    #[error("session salt is missing")]
    MissingSessionSalt,
    #[error("UDP peer is unavailable")]
    UdpPeerUnavailable,
    #[error("discovery advertisement failed: {0}")]
    Discovery(#[from] ferryx_rd_net::discovery::DiscoveryError),
    #[error("media pipeline stopped")]
    MediaStopped,
    #[error("peer lacks authenticated UDP registration capability")]
    MissingAuthenticatedRegistration,
}

#[derive(Debug)]
enum MediaEvent {
    Video(VideoFrame),
    /// Windows pipeline has no audio source yet; the variant is kept so the
    /// wire shape stays identical across platforms.
    #[allow(dead_code)]
    Audio(Vec<u8>),
    #[cfg(target_os = "windows")]
    TimedAudio {
        pcm: Vec<u8>,
        captured_at: Instant,
    },
    #[cfg(target_os = "macos")]
    MacAudio(Arc<MacAudioSlot>),
    #[cfg(target_os = "macos")]
    MacReady(Arc<crate::capture_macos::Wakeup>),
    #[cfg(target_os = "linux")]
    NativeAudio(Arc<native_pipeline::LatestAudio>),
    #[allow(dead_code)]
    Cursor(CursorUpdate, Option<u32>, Option<CursorShape>),
    Error(String),
}

/// Platform-neutral encoded frame handed from a [`MediaSource`] to the wire.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub data: Vec<u8>,
    pub is_key_frame: bool,
    pub capture_at: Instant,
    pub encode_started_at: Instant,
    pub encode_completed_at: Instant,
}

/// Platform-neutral display geometry shared by every media backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayInfo {
    pub desktop_x: i32,
    pub desktop_y: i32,
    pub logical_width: u32,
    pub logical_height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub scale_factor_milli: u32,
}

impl DisplayInfo {
    pub fn scale_factor(self) -> f32 {
        self.scale_factor_milli as f32 / 1_000.0
    }
}

/// Deterministic media description for [`HostServer::bind_synthetic_for_test`].
///
/// Dev-only: embedder integration tests describe the stream they need instead of
/// depending on a display, a capture permission or an encoder.
#[cfg(feature = "testing")]
#[derive(Debug, Clone)]
pub struct SyntheticHostSpec {
    /// Encoded frame bytes put on the wire verbatim. Every synthetic frame is a
    /// key frame, so the sender never waits for a reference frame to arrive.
    pub keyframe_bytes: Vec<u8>,
    /// Codec the synthetic pipeline reports to the guest in `StreamOptionsActive`.
    pub codec: StreamCodecPreference,
    /// 48 kHz stereo f32 little-endian PCM, streamed in 10 ms blocks.
    pub audio_pcm_48khz_f32_le: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Wall-clock spacing between synthetic frames.
    pub frame_interval: Duration,
    /// Behave like a host whose platform input injector could not be created.
    pub refuses_input: bool,
}

/// The interface addresses a direct path is offered on (see
/// [`ferryx_rd_net::direct_path::local_ipv4_candidates`]) at which this process receives a
/// datagram it sends to itself, from that same address (Docker's NAT rewrites the source of a
/// datagram to one of its own bridge addresses).
///
/// Dev-only: loopback direct-path tests run the host and the client in one process, so they can
/// only exercise the path on an address the host firewall delivers to that process. A macOS
/// application firewall that has not allowed the test executable (an unsigned `cargo test`
/// binary on a managed Mac, where the allow list cannot be changed) silently drops its UDP on
/// every non-loopback address, its own included; an empty list means the direct path cannot be
/// observed on this host, not that it is broken. Signed Ferryx builds are allowed by the same
/// firewall and are unaffected.
#[cfg(any(test, feature = "testing"))]
pub fn self_deliverable_ipv4_candidates() -> Vec<std::net::Ipv4Addr> {
    let deliverable = |ip: std::net::Ipv4Addr| -> io::Result<bool> {
        let receiver = UdpSocket::bind("0.0.0.0:0")?;
        // A datagram to one's own address arrives at once or never: the firewall drops it.
        receiver.set_read_timeout(Some(Duration::from_millis(500)))?;
        let to = SocketAddr::new(ip.into(), receiver.local_addr()?.port());
        let nonce = rand::random::<u64>().to_be_bytes();
        UdpSocket::bind("0.0.0.0:0")?.send_to(&nonce, to)?;
        let mut buffer = [0_u8; 16];
        loop {
            match receiver.recv_from(&mut buffer) {
                Ok((length, from)) if buffer[..length] == nonce => return Ok(from.ip() == ip),
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::TimedOut => return Ok(false),
                Err(error) => return Err(error),
            }
        }
    };
    ferryx_rd_net::direct_path::local_ipv4_candidates()
        .into_iter()
        .filter(|&ip| match deliverable(ip) {
            Ok(delivered) => delivered,
            Err(error) => {
                warn!(%ip, %error, "cannot probe self-delivery on a direct path candidate");
                false
            }
        })
        .collect()
}

#[cfg(feature = "testing")]
#[derive(Debug, Default)]
struct SyntheticObserved {
    restarts: Vec<(u32, u16, StreamCodecPreference)>,
    inputs: Vec<InputEvent>,
}

/// Records what a synthetic host actually received or applied.
///
/// Every wait is condition-variable backed and bounded by the caller's timeout:
/// no polling loop and no fixed sleep, so a test never passes on timing luck.
#[cfg(feature = "testing")]
#[derive(Debug, Default)]
pub struct SyntheticHostObserver {
    refuses_input: bool,
    observed: Mutex<SyntheticObserved>,
    changed: std::sync::Condvar,
}

#[cfg(feature = "testing")]
impl SyntheticHostObserver {
    /// `(fps, scale_permille, codec)` for every accepted `StreamOptionsRequest`,
    /// in arrival order.
    pub fn observed_stream_restarts(&self) -> Vec<(u32, u16, StreamCodecPreference)> {
        self.observed
            .lock()
            .expect("synthetic observer poisoned")
            .restarts
            .clone()
    }

    /// Every input event the host accepted, across both transport lanes.
    pub fn observed_inputs(&self) -> Vec<InputEvent> {
        self.observed
            .lock()
            .expect("synthetic observer poisoned")
            .inputs
            .clone()
    }

    /// Blocks until a recorded restart satisfies `predicate`, or `timeout`
    /// expires. Returns whether the predicate held.
    pub fn wait_for_restart(
        &self,
        predicate: impl Fn(&(u32, u16, StreamCodecPreference)) -> bool,
        timeout: Duration,
    ) -> bool {
        self.wait_until(
            |observed| observed.restarts.iter().any(|entry| predicate(entry)),
            timeout,
        )
    }

    /// Blocks until a recorded input event satisfies `predicate`, or `timeout`
    /// expires. Returns whether the predicate held.
    pub fn wait_for_input(
        &self,
        predicate: impl Fn(&InputEvent) -> bool,
        timeout: Duration,
    ) -> bool {
        self.wait_until(
            |observed| observed.inputs.iter().any(|event| predicate(event)),
            timeout,
        )
    }

    fn wait_until(&self, ready: impl Fn(&SyntheticObserved) -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut observed = self.observed.lock().expect("synthetic observer poisoned");
        loop {
            if ready(&observed) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            observed = self
                .changed
                .wait_timeout(observed, deadline - now)
                .expect("synthetic observer poisoned")
                .0;
        }
    }

    fn record_restart(&self, fps: u32, scale_permille: u16, codec: StreamCodecPreference) {
        self.observed
            .lock()
            .expect("synthetic observer poisoned")
            .restarts
            .push((fps, scale_permille, codec));
        self.changed.notify_all();
    }

    fn record_inputs(&self, events: &[InputEvent]) {
        if events.is_empty() {
            return;
        }
        self.observed
            .lock()
            .expect("synthetic observer poisoned")
            .inputs
            .extend_from_slice(events);
        self.changed.notify_all();
    }
}

/// Produces [`SyntheticHostSpec`] frames and audio on a fixed cadence.
#[cfg(feature = "testing")]
struct SyntheticHostSource {
    keyframe_bytes: Arc<[u8]>,
    audio_pcm: Arc<[u8]>,
    codec: StreamCodecPreference,
    frame_interval: Duration,
    capture_audio: bool,
}

#[cfg(feature = "testing")]
impl SyntheticHostSource {
    fn new(
        spec: &SyntheticHostSpec,
        codec: StreamCodecPreference,
        frame_interval: Duration,
        capture_audio: bool,
    ) -> Self {
        Self {
            keyframe_bytes: Arc::from(spec.keyframe_bytes.as_slice()),
            audio_pcm: Arc::from(spec.audio_pcm_48khz_f32_le.as_slice()),
            codec,
            frame_interval,
            capture_audio,
        }
    }
}

#[cfg(feature = "testing")]
impl MediaSource for SyntheticHostSource {
    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        _peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let producer_cancelled = Arc::clone(&cancelled);
        let keyframe_bytes = Arc::clone(&self.keyframe_bytes);
        let audio_pcm = Arc::clone(&self.audio_pcm);
        let interval = self.frame_interval.max(Duration::from_millis(1));
        let capture_audio = self.capture_audio;
        let worker = thread::Builder::new()
            .name("ferryx-rd-host-synthetic".into())
            .spawn(move || {
                let mut audio_offset = 0usize;
                while !producer_cancelled.load(Ordering::Acquire) {
                    let now = Instant::now();
                    let frame = VideoFrame {
                        data: keyframe_bytes.to_vec(),
                        is_key_frame: true,
                        capture_at: now,
                        encode_started_at: now,
                        encode_completed_at: now,
                    };
                    match sender.try_send(MediaEvent::Video(frame)) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                    if capture_audio && !audio_pcm.is_empty() {
                        let block = synthetic_audio_block(&audio_pcm, &mut audio_offset);
                        match sender.try_send(MediaEvent::Audio(block)) {
                            Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                        }
                    }
                    // The frame cadence itself, not a test poll: the producer
                    // wakes on the interval and honours cancellation between
                    // frames.
                    thread::park_timeout(interval);
                }
            })?;
        Ok(Box::new(SyntheticHostHandle {
            cancelled,
            codec: self.codec,
            worker: Some(worker),
        }))
    }
}

/// Ten milliseconds of 48 kHz stereo f32 audio, looping over `pcm`.
#[cfg(feature = "testing")]
fn synthetic_audio_block(pcm: &[u8], offset: &mut usize) -> Vec<u8> {
    const BLOCK_BYTES: usize = 480 * 2 * 4;
    // An empty spec would otherwise spin here forever on the media thread.
    if pcm.is_empty() {
        return Vec::new();
    }
    let mut block = Vec::with_capacity(BLOCK_BYTES);
    while block.len() < BLOCK_BYTES {
        let take = (pcm.len() - *offset).min(BLOCK_BYTES - block.len());
        block.extend_from_slice(&pcm[*offset..*offset + take]);
        *offset += take;
        if *offset >= pcm.len() {
            *offset = 0;
        }
    }
    block
}

#[cfg(feature = "testing")]
struct SyntheticHostHandle {
    cancelled: Arc<AtomicBool>,
    codec: StreamCodecPreference,
    worker: Option<thread::JoinHandle<()>>,
}

#[cfg(feature = "testing")]
impl MediaHandle for SyntheticHostHandle {
    fn codec(&self) -> StreamCodecPreference {
        self.codec
    }

    fn force_key_frame(&self) -> Result<(), SessionError> {
        // Every synthetic frame is already a key frame.
        Ok(())
    }

    fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
        Ok(())
    }

    fn stop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            if worker.join().is_err() {
                warn!("synthetic host media worker panicked");
            }
        }
    }
}

#[cfg(feature = "testing")]
impl Drop for SyntheticHostHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(target_os = "windows")]
const WINDOWS_DEFAULT_BITRATE: u32 = 100_000_000;

#[cfg(target_os = "linux")]
const LINUX_DEFAULT_BITRATE: u32 = 100_000_000;

/// Initial quality budget in bits/pixel/frame, never exceeding the user cap.
fn starting_bitrate(
    width: u32,
    height: u32,
    fps: u32,
    codec: StreamCodecPreference,
    cap: u32,
) -> u32 {
    let divisor = if codec == StreamCodecPreference::H264 {
        6
    } else {
        10
    };
    let estimate = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(u64::from(fps))
        / divisor;
    estimate
        .clamp(1, u64::from(u32::MAX))
        .min(u64::from(cap.max(1))) as u32
}

/// Selects the focused output name from compositor monitor information,
/// falling back to the first available named monitor if none is marked focused.
pub fn select_focused_output(monitors: &serde_json::Value) -> Option<String> {
    let array = monitors.as_array()?;
    if let Some(name) = array
        .iter()
        .find(|monitor| monitor.get("focused").and_then(serde_json::Value::as_bool) == Some(true))
        .and_then(|monitor| monitor.get("name"))
        .and_then(serde_json::Value::as_str)
    {
        return Some(name.to_owned());
    }
    array
        .iter()
        .find_map(|monitor| monitor.get("name").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
}

/// Resolves the output target based on strict precedence:
/// 1. Explicit CLI argument (`--output <NAME>`) — strict, preserved as-is.
/// 2. Explicit environment variable (`MAHO_OUTPUT=<NAME>`) — strict, preserved as-is.
/// 3. Auto-detection via compositor monitor information:
///    a. If a monitor has `"focused": true`, select it.
///    b. If no monitor is focused, fall back to the first available named monitor.
///    c. If no monitors are available, return `None`.
pub fn resolve_output_target(
    cli_output: Option<String>,
    env_output: Option<String>,
    monitors: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(name) = cli_output.filter(|s| !s.trim().is_empty()) {
        return Some(name);
    }
    if let Some(name) = env_output.filter(|s| !s.trim().is_empty()) {
        return Some(name);
    }
    let monitors = monitors?;
    select_focused_output(monitors)
}

/// Returns true if the output name represents a virtual/headless output.
///
/// Compositors like Hyprland create virtual outputs named `HEADLESS-N` (e.g.,
/// `HEADLESS-1`). If a physical monitor drops transiently, we must avoid
/// falling back to a virtual output that displays a blank virtual screen when a
/// real non-virtual monitor is available.
#[cfg(any(target_os = "linux", test))]
pub fn output_is_virtual(name: &str) -> bool {
    name.starts_with("HEADLESS")
}

/// Fallback output selector when a pinned output is missing.
///
/// Priority:
/// 1. Focused monitor, if not virtual;
/// 2. Otherwise the first non-virtual monitor;
/// 3. Otherwise the focused monitor;
/// 4. Otherwise the first monitor;
/// 5. Otherwise None.
#[cfg(any(target_os = "linux", test))]
fn select_fallback_output(monitors: &serde_json::Value) -> Option<String> {
    let array = monitors.as_array()?;

    // 1. Focused monitor, if not virtual
    let focused = array
        .iter()
        .find(|m| m.get("focused").and_then(serde_json::Value::as_bool) == Some(true))
        .and_then(|m| m.get("name"))
        .and_then(serde_json::Value::as_str);

    if let Some(name) = focused {
        if !output_is_virtual(name) {
            return Some(name.to_owned());
        }
    }

    // 2. First non-virtual monitor
    if let Some(name) = array
        .iter()
        .filter_map(|m| m.get("name").and_then(serde_json::Value::as_str))
        .find(|name| !output_is_virtual(name))
    {
        return Some(name.to_owned());
    }

    // 3. Focused monitor (even if virtual)
    if let Some(name) = focused {
        return Some(name.to_owned());
    }

    // 4. First monitor (even if virtual)
    if let Some(name) = array
        .iter()
        .find_map(|m| m.get("name").and_then(serde_json::Value::as_str))
    {
        return Some(name.to_owned());
    }

    // 5. None
    None
}

/// Re-probes the effective output name when a pinned output is missing.
///
/// A pinned output that the compositor temporarily stops advertising (monitor
/// unplugged or renamed) must not kill every later session until a manual
/// restart.
#[cfg(any(target_os = "linux", test))]
pub fn reprobe_output_if_missing(
    pinned: Option<&str>,
    monitors: Option<&serde_json::Value>,
) -> Option<String> {
    let monitors = match monitors {
        Some(m) => m,
        None => return pinned.map(str::to_owned),
    };
    if let Some(name) = pinned {
        let array = monitors.as_array();
        let present = array.is_some_and(|list| {
            list.iter()
                .any(|m| m.get("name").and_then(serde_json::Value::as_str) == Some(name))
        });
        if present {
            return Some(name.to_owned());
        }
        let fallback = select_fallback_output(monitors);
        tracing::warn!(
            pinned = name,
            fallback = fallback.as_deref(),
            "pinned output {name} not found in compositor monitors; falling back to {fallback:?}"
        );
        fallback
    } else {
        select_focused_output(monitors)
    }
}

#[cfg(target_os = "linux")]
fn reprobe_output_name(pinned: Option<&str>) -> Option<String> {
    let monitors = probe_hyprland_monitors();
    reprobe_output_if_missing(pinned, monitors.as_ref())
}

/// Lists live-looking Hyprland instance signatures, newest first.
///
/// Deliberately ignores `HYPRLAND_INSTANCE_SIGNATURE`: that variable is the one
/// under suspicion here, because a daemon started before a Hyprland restart
/// keeps the dead signature for its whole lifetime. Instance directories and
/// their sockets outlive the compositor that created them, so ordering by
/// modification time is what puts the live instance first; the caller still
/// probes each candidate, since only a successful probe proves liveness.
#[cfg(target_os = "linux")]
fn hyprland_instance_candidates() -> Vec<String> {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            let uid = unsafe { libc::getuid() };
            std::path::PathBuf::from(format!("/run/user/{uid}"))
        });
    let hypr_dir = runtime_dir.join("hypr");
    let Ok(entries) = std::fs::read_dir(hypr_dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() || !path.join(".socket.sock").exists() {
                return None;
            }
            let name = path.file_name().and_then(|name| name.to_str())?.to_owned();
            let modified = entry.metadata().ok().and_then(|meta| meta.modified().ok());
            Some((modified.unwrap_or(std::time::UNIX_EPOCH), name))
        })
        .collect();
    candidates.sort_by_key(|left| std::cmp::Reverse(left.0));
    candidates.into_iter().map(|(_, name)| name).collect()
}

/// Runs `hyprctl monitors -j` against an explicit instance signature.
///
/// A `None` signature drops any inherited `HYPRLAND_INSTANCE_SIGNATURE` instead
/// of leaving it for `hyprctl` to pick up: the callers only reach the bare probe
/// once the inherited value is known to be empty or already proven stale, so
/// passing it through would just fail the same way a second time.
#[cfg(target_os = "linux")]
fn hyprland_monitors_with_signature(signature: Option<&str>) -> Option<serde_json::Value> {
    let mut cmd = std::process::Command::new("hyprctl");
    match signature {
        Some(signature) => {
            cmd.arg("-i").arg(signature);
        }
        None => {
            cmd.env_remove("HYPRLAND_INSTANCE_SIGNATURE");
        }
    }
    cmd.arg("monitors").arg("-j");
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// Resolves monitor topology, rediscovering the instance when the inherited
/// signature is stale.
///
/// An inherited signature that no longer names a live instance makes `hyprctl`
/// exit non-zero. Treating that as "no compositor" silently degrades input
/// geometry to a single-output fallback sized to the captured output, which
/// then scales every pointer coordinate across the real desktop width and
/// sends the remote cursor to the wrong place.
#[cfg(target_os = "linux")]
fn hyprland_monitors_from_candidates<F>(
    inherited: Option<&str>,
    candidates: &[String],
    mut probe: F,
) -> Option<serde_json::Value>
where
    F: FnMut(Option<&str>) -> Option<serde_json::Value>,
{
    if let Some(signature) = inherited.filter(|signature| !signature.is_empty()) {
        if let Some(monitors) = probe(Some(signature)) {
            return Some(monitors);
        }
        warn!(
            signature,
            "HYPRLAND_INSTANCE_SIGNATURE is stale; rediscovering the live Hyprland instance"
        );
    }
    for signature in candidates {
        if Some(signature.as_str()) == inherited {
            continue;
        }
        if let Some(monitors) = probe(Some(signature)) {
            return Some(monitors);
        }
    }
    probe(None)
}

/// Probes Hyprland monitors using `hyprctl monitors -j`.
#[cfg(target_os = "linux")]
pub fn probe_hyprland_monitors() -> Option<serde_json::Value> {
    hyprland_live_instance().map(|(_, monitors)| monitors)
}

/// The signature `hyprctl` answered on (`None` for the bare probe) and its monitors.
#[cfg(target_os = "linux")]
pub(crate) fn hyprland_live_instance() -> Option<(Option<String>, serde_json::Value)> {
    let inherited = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
    let candidates = hyprland_instance_candidates();
    let mut live = None;
    let monitors = hyprland_monitors_from_candidates(inherited.as_deref(), &candidates, |sig| {
        let monitors = hyprland_monitors_with_signature(sig)?;
        live = Some(sig.map(str::to_owned));
        Some(monitors)
    })?;
    Some((live?, monitors))
}

/// Derives `OutputGeometry` from compositor monitor topology.
///
/// Resolves the selected output's logical position and bounds within the full
/// multi-monitor desktop space, accounting for compositor offsets, monitor
/// scaling, and rotation transforms.
#[cfg(target_os = "linux")]
fn output_geometry_from_monitors(
    monitors: &serde_json::Value,
    target_output_name: Option<&str>,
) -> Option<crate::inject_linux::OutputGeometry> {
    let array = monitors.as_array()?;
    if array.is_empty() {
        return None;
    }

    struct MonitorInfo<'a> {
        name: &'a str,
        x: i32,
        y: i32,
        logical_w: u32,
        logical_h: u32,
        focused: bool,
    }

    let mut active_monitors = Vec::new();

    for item in array {
        let disabled = item
            .get("disabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if disabled {
            continue;
        }

        let name = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let x = item
            .get("x")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0) as i32;
        let y = item
            .get("y")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0) as i32;
        let width = item
            .get("width")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let height = item
            .get("height")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        let scale = item
            .get("scale")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        let transform = item
            .get("transform")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let focused = item
            .get("focused")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);

        if width <= 0.0 || height <= 0.0 {
            continue;
        }

        let (mode_w, mode_h) = match transform {
            1 | 3 | 5 | 7 => (height, width),
            _ => (width, height),
        };
        let effective_scale = if scale > 0.0 { scale } else { 1.0 };
        let logical_w = ((mode_w / effective_scale).round() as u32).max(1);
        let logical_h = ((mode_h / effective_scale).round() as u32).max(1);

        active_monitors.push(MonitorInfo {
            name,
            x,
            y,
            logical_w,
            logical_h,
            focused,
        });
    }

    if active_monitors.is_empty() {
        return None;
    }

    let desktop_x = active_monitors.iter().map(|m| m.x).min().unwrap();
    let desktop_y = active_monitors.iter().map(|m| m.y).min().unwrap();
    let desktop_max_x = active_monitors
        .iter()
        .map(|m| m.x as i64 + m.logical_w as i64)
        .max()
        .unwrap();
    let desktop_max_y = active_monitors
        .iter()
        .map(|m| m.y as i64 + m.logical_h as i64)
        .max()
        .unwrap();
    let desktop_width = (desktop_max_x - desktop_x as i64).max(1) as u32;
    let desktop_height = (desktop_max_y - desktop_y as i64).max(1) as u32;

    let target = match target_output_name {
        Some(name) => active_monitors.iter().find(|m| m.name == name)?,
        None => active_monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| active_monitors.first())?,
    };

    Some(crate::inject_linux::OutputGeometry {
        x: target.x,
        y: target.y,
        width: target.logical_w,
        height: target.logical_h,
        desktop_x,
        desktop_y,
        desktop_width,
        desktop_height,
    })
}

/// Probes compositor topology to compute the target output geometry and full desktop bounds.
#[cfg(target_os = "linux")]
fn probe_linux_input_geometry(
    target_output_name: Option<&str>,
) -> Option<crate::inject_linux::OutputGeometry> {
    let monitors = probe_hyprland_monitors()?;
    output_geometry_from_monitors(&monitors, target_output_name)
}

/// Name of the compositor's focused output, for hosts that expose several
/// outputs (e.g. Hyprland headless outputs). Best effort: None when the
/// compositor is unknown or the probe fails, which makes the capture fall
/// back to the first output.
#[cfg(target_os = "linux")]
pub fn focused_output_name() -> Option<String> {
    let monitors = probe_hyprland_monitors();
    resolve_output_target(None, std::env::var("MAHO_OUTPUT").ok(), monitors.as_ref())
}

/// Truncates a UTF-8 string to at most `max_bytes` without slicing through a code point.
fn truncate_str_to_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Probes connected displays via `xrandr --query` on Linux desktops outside Hyprland
/// (X11 and XWayland under GNOME/KDE/Sway/i3).
#[cfg(target_os = "linux")]
fn probe_xrandr_monitors() -> Vec<HostDisplay> {
    let Ok(output) = std::process::Command::new("xrandr").arg("--query").output() else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_xrandr_monitors(&String::from_utf8_lossy(&output.stdout))
}

/// Parses `xrandr --query` connected output lines (e.g. `DP-1 connected primary 2560x1440+0+0 ...`)
/// into [`HostDisplay`] entries.
#[cfg(any(target_os = "linux", test))]
fn parse_xrandr_monitors(stdout: &str) -> Vec<HostDisplay> {
    let mut displays = Vec::new();
    for line in stdout.lines() {
        if displays.len() >= ferryx_rd_proto::MAX_HOST_DISPLAYS {
            break;
        }
        let mut parts = line.split_whitespace();
        let Some(raw_name) = parts.next() else {
            continue;
        };
        if parts.next() != Some("connected") {
            continue;
        }
        let mut primary = false;
        let mut geom: Option<(u32, u32)> = None;
        for token in parts {
            if token == "primary" {
                primary = true;
                continue;
            }
            // Match WxH+X+Y (e.g. 2560x1440+1920+0).
            if let Some((size_part, _offset)) = token.split_once('+') {
                if let Some((w_str, h_str)) = size_part.split_once('x') {
                    if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) {
                        if w > 0 && h > 0 {
                            geom = Some((w, h));
                            break;
                        }
                    }
                }
            }
        }
        if let Some((width, height)) = geom {
            let index = displays.len() as u8;
            let name = truncate_str_to_bytes(raw_name, MAX_HOST_DISPLAY_NAME_BYTES).to_string();
            displays.push(HostDisplay {
                index,
                width,
                height,
                primary,
                name,
            });
        }
    }
    if !displays.is_empty() && !displays.iter().any(|d| d.primary) {
        displays[0].primary = true;
    }
    displays
}

/// Resolves initial macOS input geometry at connection start so a display
/// resolution, scale, or origin change while idle does not misalign pointer
/// events until the first topology poll.
#[cfg(any(target_os = "macos", test))]
fn resolve_initial_mac_display<FById, FMain>(
    output_name: Option<&str>,
    fallback: DisplayInfo,
    probe_by_id: FById,
    probe_main: FMain,
) -> DisplayInfo
where
    FById: FnOnce(u32) -> Option<DisplayInfo>,
    FMain: FnOnce() -> Option<DisplayInfo>,
{
    output_name
        .and_then(|id| id.parse::<u32>().ok())
        .and_then(probe_by_id)
        .or_else(probe_main)
        .unwrap_or(fallback)
}

/// Enumerates host displays for HostDisplayList control messages.
pub fn host_displays(config: &HostConfig) -> Vec<HostDisplay> {
    #[cfg(all(target_os = "macos", not(test)))]
    if let Ok(ids) = core_graphics::display::CGDisplay::active_displays() {
        let displays: Vec<_> = ids
            .into_iter()
            .take(ferryx_rd_proto::MAX_HOST_DISPLAYS)
            .filter_map(|id| {
                ScreenCapture::display_info_for(id)
                    .ok()
                    .map(|info| (id, info))
            })
            .enumerate()
            .map(|(index, (id, info))| HostDisplay {
                index: index as u8,
                width: info.pixel_width,
                height: info.pixel_height,
                primary: id == core_graphics::display::CGDisplay::main().id,
                name: id.to_string(),
            })
            .collect();
        if !displays.is_empty() {
            return displays;
        }
    }
    #[cfg(all(target_os = "windows", not(test)))]
    if let Ok(displays) = crate::capture_windows::enumerate_displays() {
        if !displays.is_empty() {
            return displays;
        }
    }
    #[cfg(all(target_os = "linux", not(test)))]
    {
        if let Some(monitors) = probe_hyprland_monitors() {
            if let Some(array) = monitors.as_array() {
                let mut displays = Vec::new();
                for item in array {
                    if displays.len() >= ferryx_rd_proto::MAX_HOST_DISPLAYS {
                        break;
                    }
                    let disabled = item
                        .get("disabled")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if disabled {
                        continue;
                    }
                    let raw_name = item
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("output");
                    let name =
                        truncate_str_to_bytes(raw_name, MAX_HOST_DISPLAY_NAME_BYTES).to_string();
                    let width = item
                        .get("width")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0)
                        .max(0.0) as u32;
                    let height = item
                        .get("height")
                        .and_then(serde_json::Value::as_f64)
                        .unwrap_or(0.0)
                        .max(0.0) as u32;
                    let primary = item
                        .get("focused")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    let index = displays.len() as u8;
                    displays.push(HostDisplay {
                        index,
                        width,
                        height,
                        primary,
                        name,
                    });
                }
                if !displays.is_empty() {
                    return displays;
                }
            }
        }
        let xrandr_displays = probe_xrandr_monitors();
        if !xrandr_displays.is_empty() {
            return xrandr_displays;
        }
    }

    let raw_name = if config.host_name.is_empty() {
        "primary"
    } else {
        &config.host_name
    };
    let name = truncate_str_to_bytes(raw_name, MAX_HOST_DISPLAY_NAME_BYTES).to_string();
    vec![HostDisplay {
        index: 0,
        width: config.display.pixel_width,
        height: config.display.pixel_height,
        primary: true,
        name,
    }]
}

/// Validates requested stream options against bounds and available displays.
pub fn validate_stream_options(
    request: &ferryx_rd_proto::StreamOptionsRequest,
    displays: &[ferryx_rd_proto::HostDisplay],
) -> Result<(), (ferryx_rd_proto::StreamConfigurationErrorCode, String)> {
    if !(100..=1000).contains(&request.scale_permille) {
        return Err((
            ferryx_rd_proto::StreamConfigurationErrorCode::UnsupportedDimensions,
            format!(
                "unsupported scale {} permille; must be 100..=1000",
                request.scale_permille
            ),
        ));
    }
    if !(1..=240).contains(&request.fps) {
        return Err((
            ferryx_rd_proto::StreamConfigurationErrorCode::UnsupportedFps,
            format!("unsupported fps {}; must be 1..=240", request.fps),
        ));
    }
    if (request.display_index as usize) >= displays.len() {
        return Err((
            ferryx_rd_proto::StreamConfigurationErrorCode::InvalidRequest,
            format!(
                "display index {} out of range; {} displays available",
                request.display_index,
                displays.len()
            ),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const SESSION_MEDIA_QUEUE_DEPTH: usize = 2;
#[cfg(not(target_os = "macos"))]
const SESSION_MEDIA_QUEUE_DEPTH: usize = 4;

/// Delta frames the UDP sender holds while an earlier frame is still being paced.
///
/// Off macOS this covers every frame that arrives during the full
/// [`VIDEO_SEND_DEADLINE`] (plus the one in flight): overflowing abandons the
/// pending frame and forces an IDR, so a limit below the frames a slow link
/// still delivers inside the deadline would turn them into IDR cascades.
fn queued_video_limit(fps: u32) -> usize {
    if cfg!(target_os = "macos") {
        return 16;
    }
    let window_ms = VIDEO_SEND_DEADLINE.as_millis() as usize;
    (fps as usize * window_ms / 1000 + 1).clamp(SESSION_MEDIA_QUEUE_DEPTH, 16)
}

trait MediaHandle: Send {
    #[cfg(target_os = "macos")]
    fn readiness(&self) -> Option<Result<(), String>> {
        Some(Ok(()))
    }
    #[cfg(target_os = "linux")]
    fn take_audio_error(&self) -> Option<String> {
        None
    }
    fn codec(&self) -> StreamCodecPreference {
        StreamCodecPreference::H264
    }
    /// Frames submitted to the encoder from this instant on show a still screen: see
    /// `idle_gate`. `None` while the screen is active.
    fn idle_since(&self) -> Option<Instant> {
        None
    }
    fn force_key_frame(&self) -> Result<(), SessionError>;
    fn update_bitrate(&self, bitrate: u32) -> Result<(), SessionError>;
    fn stop(&mut self);
}

/// Supervisor-visible handle to a session's media pipeline.
///
/// A session thread can block in a syscall that never returns, in which case
/// its stack never unwinds and nothing it owns is ever dropped. The capture and
/// encode workers would then keep running at full cost with no client attached.
/// Publishing the pipeline here lets the watchdog stop it from outside, which
/// is the only cleanup available once the owning thread is wedged.
type PipelineSlot = Arc<Mutex<Option<Box<dyn MediaHandle>>>>;

/// Stops a session's media pipeline from outside its own thread.
///
/// Returns true when a pipeline was still registered and has been stopped. The
/// handle is taken out of the slot before `stop()` runs, so the join it performs
/// never happens while the slot is locked.
fn stop_pipeline(slot: &PipelineSlot) -> bool {
    let handle = slot.lock().ok().and_then(|mut slot| slot.take());
    match handle {
        Some(mut handle) => {
            warn!("stopping a media pipeline whose session thread did not unwind");
            handle.stop();
            true
        }
        None => false,
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacRecoveryBudget {
    peer_capabilities: Capabilities,
    attempts: u8,
    healthy_since: Option<Instant>,
}

#[cfg(target_os = "macos")]
impl MacRecoveryBudget {
    const HEALTHY_INTERVAL: Duration = Duration::from_secs(30);

    fn ready(&mut self, now: Instant) {
        if self.attempts > 0 {
            self.healthy_since = Some(now);
        }
    }

    fn observe_health(&mut self, now: Instant, media_failed: bool) {
        if media_failed {
            self.healthy_since = None;
        } else if self
            .healthy_since
            .is_some_and(|since| now.saturating_duration_since(since) >= Self::HEALTHY_INTERVAL)
        {
            self.attempts = 0;
            self.healthy_since = None;
        }
    }

    fn start(
        &mut self,
        source: &dyn MediaSource,
        sender: SyncSender<MediaEvent>,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        if self.attempts >= 2 {
            return Err(SessionError::Io(io::Error::other(
                "macOS capture recovery exhausted after two consecutive attempts",
            )));
        }
        self.attempts += 1;
        self.healthy_since = None;
        source.start_with_capabilities(sender, self.peer_capabilities)
    }
}

/// Changes that arrive while a replacement pipeline is still starting. They are
/// kept until it settles; dropping them leaves the viewer on a dead stream.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct DeferredMacChanges {
    media_failed: bool,
    resized: bool,
}

#[cfg(target_os = "macos")]
impl DeferredMacChanges {
    /// Whether the active pipeline's failure can be recovered from now.
    fn take_media_failure(&mut self, replacing: bool, failed: bool) -> bool {
        self.media_failed |= failed;
        !replacing && std::mem::take(&mut self.media_failed)
    }

    /// The replacement took over, so failures of the pipeline it replaced are moot.
    fn replaced(&mut self) {
        self.media_failed = false;
    }
}

/// Stream size for a display at `scale_permille`, rounded down to even sides.
fn scaled_stream_size(display: &HostDisplay, scale_permille: u16) -> (u32, u32) {
    let side =
        |side: u32| ((u64::from(side) * u64::from(scale_permille) / 1000) as u32 & !1).max(2);
    (side(display.width), side(display.height))
}

#[cfg(target_os = "macos")]
struct PendingMacPipeline {
    handle: Box<dyn MediaHandle>,
    receiver: Receiver<MediaEvent>,
    restart: StreamRestart,
    response: Option<StreamOptionsActive>,
}

trait MediaSource: Send + Sync {
    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError>;
    #[cfg(target_os = "windows")]
    fn supports_cpu_scaling(&self) -> bool {
        true
    }
    #[cfg(target_os = "windows")]
    fn output_target(&self) -> Option<TargetDisplay> {
        None
    }
    #[cfg(test)]
    fn sender_exited(&self) {}
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct MacAudioSlot {
    packets: Mutex<std::collections::VecDeque<(Instant, Vec<u8>)>>,
    skipped: std::sync::atomic::AtomicU32,
}

#[cfg(target_os = "macos")]
impl MacAudioSlot {
    const DEADLINE: Duration = Duration::from_millis(100);
    const CAPACITY: usize = 5;

    fn publish(&self, captured_at: Instant, bytes: Vec<u8>, now: Instant) {
        if now.saturating_duration_since(captured_at) > Self::DEADLINE {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut packets = self.packets.lock().expect("audio queue poisoned");
        while packets
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > Self::DEADLINE)
            || packets.len() >= Self::CAPACITY
        {
            packets.pop_front();
            self.skipped.fetch_add(1, Ordering::Relaxed);
        }
        packets.push_back((captured_at, bytes));
    }

    fn take(&self, now: Instant) -> Option<Vec<u8>> {
        self.take_timed(now).map(|(_, bytes)| bytes)
    }

    fn take_timed(&self, now: Instant) -> Option<(Instant, Vec<u8>)> {
        let mut packets = self.packets.lock().expect("audio queue poisoned");
        while let Some((captured_at, bytes)) = packets.pop_front() {
            if now.saturating_duration_since(captured_at) <= Self::DEADLINE {
                return Some((captured_at, bytes));
            }
            self.skipped.fetch_add(1, Ordering::Relaxed);
        }
        None
    }
}

#[cfg(target_os = "macos")]
struct MacMediaSource {
    config: CaptureConfig,
    encoder: EncoderConfig,
    codec: VtCodec,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacMediaControls {
    force_key_frame: bool,
    bitrate: Option<u32>,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct MacMediaState {
    ready: Mutex<Option<Result<(), String>>>,
    cancelled: std::sync::atomic::AtomicBool,
    controls: Mutex<MacMediaControls>,
    /// A forced keyframe may find no new picture to encode: see `idle_gate`.
    refresh: std::sync::atomic::AtomicBool,
    /// See [`MediaHandle::idle_since`].
    idle_since: Mutex<Option<Instant>>,
    encoder: Mutex<Option<Arc<VideoToolboxEncoder>>>,
    wakeup: Mutex<Option<Arc<crate::capture_macos::Wakeup>>>,
    terminal: Mutex<Option<Arc<crate::capture_macos::TerminalSignal>>>,
}

#[cfg(target_os = "macos")]
impl MacMediaState {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    fn set_idle_since(&self, since: Option<Instant>) {
        *self.idle_since.lock().expect("media idle state poisoned") = since;
    }

    // Keep the pending compressed packet until sent. Only cancellation or an
    // output disconnect may abandon it; raw capture has its own bounded queue.
    fn publish(&self, sender: &SyncSender<MediaEvent>, mut event: MediaEvent) -> bool {
        let error_deadline =
            matches!(event, MediaEvent::Error(_)).then(|| Instant::now() + Duration::from_secs(1));
        while !self.is_cancelled() {
            if error_deadline.is_none()
                && self
                    .terminal
                    .lock()
                    .expect("media terminal poisoned")
                    .as_ref()
                    .is_some_and(|terminal| terminal.get().is_some())
            {
                return false;
            }
            if error_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return false;
            }
            match sender.try_send(event) {
                Ok(()) => return true,
                Err(mpsc::TrySendError::Full(pending)) => event = pending,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
            let wakeup = self.wakeup.lock().expect("media wakeup poisoned").clone();
            if let Some(wakeup) = wakeup {
                wakeup.wait(Duration::from_secs(1));
            } else if let Some(deadline) = error_deadline {
                thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
            } else {
                thread::park();
            }
        }
        false
    }

    fn flush_controls(
        &self,
        sender: &SyncSender<crate::encode_vt::Command>,
    ) -> Result<(), SessionError> {
        use crate::encode_vt::Command;
        let mut controls = self
            .controls
            .lock()
            .map_err(|_| SessionError::MediaStopped)?;
        if controls.force_key_frame {
            match sender.try_send(Command::ForceKeyFrame) {
                Ok(()) => controls.force_key_frame = false,
                Err(mpsc::TrySendError::Full(_)) => return Ok(()),
                Err(mpsc::TrySendError::Disconnected(_)) => return Err(SessionError::MediaStopped),
            }
        }
        if let Some(bitrate) = controls.bitrate {
            match sender.try_send(Command::UpdateBitrate(bitrate)) {
                Ok(()) => controls.bitrate = None,
                Err(mpsc::TrySendError::Full(_)) => {}
                Err(mpsc::TrySendError::Disconnected(_)) => return Err(SessionError::MediaStopped),
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
struct MacMediaHandle {
    state: Arc<MacMediaState>,
    worker: Option<thread::JoinHandle<()>>,
}

// Created and destroyed on the owner thread, including encoder init failures.
#[cfg(target_os = "macos")]
struct MacCaptureOwner(Option<ScreenCapture>);

#[cfg(target_os = "macos")]
impl Drop for MacCaptureOwner {
    fn drop(&mut self) {
        if let Some(capture) = self.0.take() {
            if let Err(error) = capture.stop() {
                warn!(%error, "macOS capture stop failed");
            }
        }
    }
}

/// See [`audio_stall::run`]: one audio restart at a time in this process.
#[cfg(target_os = "macos")]
static MAC_AUDIO_RESTARTING: AtomicBool = AtomicBool::new(false);

/// The capture that stands in for lost audio; dropping it stops it.
#[cfg(target_os = "macos")]
struct MacStandInCapture {
    _capture: ScreenCapture,
}

// SAFETY: it moves from the thread that started it to the one that keeps it, and only one of them
// ever has it. ScreenCaptureKit itself hands it over from its own queue when the start completes,
// and stopping it is a message to the stream that may come from any thread.
#[cfg(target_os = "macos")]
unsafe impl Send for MacStandInCapture {}

#[cfg(target_os = "macos")]
impl MacMediaHandle {
    fn spawn(
        sender: SyncSender<MediaEvent>,
        run: impl FnOnce(&Arc<MacMediaState>, &SyncSender<MediaEvent>) -> Result<(), SessionError>
            + Send
            + 'static,
    ) -> Result<Self, SessionError> {
        let state = Arc::new(MacMediaState::default());
        let worker_state = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name("ferryx-rd-host-macos-media".into())
            .spawn(move || {
                if let Err(error) = run(&worker_state, &sender) {
                    *worker_state.ready.lock().expect("media readiness poisoned") =
                        Some(Err(error.to_string()));
                    if !worker_state.is_cancelled() {
                        worker_state.publish(&sender, MediaEvent::Error(error.to_string()));
                    }
                }
                worker_state
                    .cancelled
                    .store(true, std::sync::atomic::Ordering::Release);
            })?;
        Ok(Self {
            state,
            worker: Some(worker),
        })
    }

    fn wake(&self) {
        if let Some(wakeup) = self
            .state
            .wakeup
            .lock()
            .expect("media wakeup poisoned")
            .as_ref()
        {
            wakeup.notify();
        }
        if let Some(worker) = &self.worker {
            worker.thread().unpark();
        }
    }
}

#[cfg(target_os = "macos")]
impl MediaSource for MacMediaSource {
    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        let independent = peer.contains(Capabilities::CURSOR_SHAPE);
        let config = self.config;
        let encoder_config = self.encoder;
        let codec = self.codec;
        let handle = MacMediaHandle::spawn(sender, move |state, sender| {
            // SCK objects never cross this thread boundary. The caller already
            // owns the cancellation handle while native callbacks are pending.
            let (capture, capture_rx) = ScreenCapture::start_surface_with_cursor_cancellable(
                config,
                !independent,
                &state.cancelled,
                Instant::now() + Duration::from_secs(15),
            )?;
            let capture_display = capture.display();
            let _capture = MacCaptureOwner(Some(capture));
            let mut cursor_worker = native_pipeline::Workers::<()>::new();
            if independent {
                let display = capture_display;
                let cursor_sender = sender.clone();
                cursor_worker.spawn("maho-macos-cursor", false, move |handoff| {
                    let mut cache = crate::cursor::ShapeCache::default();
                    let mut previous = None;
                    let mut pending_shape = None;
                    while !handoff.is_stopped() {
                        let started = Instant::now();
                        let shape_id =
                            if let Some((id, changed)) = crate::cursor::mac_shape(&mut cache) {
                                if changed.is_some() {
                                    pending_shape = changed;
                                }
                                Some(id)
                            } else {
                                pending_shape = None;
                                cache = crate::cursor::ShapeCache::default();
                                None
                            };
                        if let Ok((x, y)) = ScreenCapture::cursor_position(display) {
                            let current = (x, y, shape_id);
                            if previous != Some(current) || pending_shape.is_some() {
                                let update = CursorUpdate {
                                    x,
                                    y,
                                    cursor_type: u8::from(x >= 0.0 && y >= 0.0),
                                };
                                match cursor_sender.try_send(MediaEvent::Cursor(
                                    update,
                                    shape_id,
                                    pending_shape.take(),
                                )) {
                                    Ok(()) => previous = Some(current),
                                    Err(mpsc::TrySendError::Full(MediaEvent::Cursor(
                                        _,
                                        _,
                                        shape,
                                    ))) => pending_shape = shape,
                                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                                    Err(_) => unreachable!(),
                                }
                            }
                        }
                        handoff.pace_until(started + Duration::from_nanos(1_000_000_000 / 240));
                    }
                })?;
                cursor_worker.handoff.activate();
            }
            if state.is_cancelled() {
                return Ok(());
            }
            let (encoder, encoded_rx) = VideoToolboxEncoder::start_hardware_fallback(
                encoder_config,
                EncoderOptions {
                    codec,
                    input: InputKind::Nv12Surface,
                    require_hardware: true,
                    wakeup: Some(Arc::clone(&capture_rx.wakeup)),
                },
            )?;
            info!(codec = ?encoder.info().codec, hardware = encoder.is_hardware(), "macOS encoder initialized");
            *state.terminal.lock().expect("media terminal poisoned") =
                Some(Arc::clone(&capture_rx.terminal));
            *state.wakeup.lock().expect("media wakeup poisoned") =
                Some(Arc::clone(&capture_rx.wakeup));
            let encoder = Arc::new(encoder);
            *state.encoder.lock().expect("media encoder poisoned") = Some(Arc::clone(&encoder));
            if !state.publish(sender, MediaEvent::MacReady(Arc::clone(&capture_rx.wakeup))) {
                state.encoder.lock().expect("media encoder poisoned").take();
                return Ok(());
            }
            let audio_allowed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let audio_ready = Arc::clone(&audio_allowed);
            let audio_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let audio_stopped = Arc::clone(&audio_stop);
            let audio_state = Arc::clone(state);
            let audio_sender = sender.clone();
            let audio = thread::Builder::new()
                .name("ferryx-rd-host-macos-audio".into())
                .spawn(move || {
                    let slot = Arc::new(MacAudioSlot::default());
                    let restart_stop = Arc::clone(&audio_stopped);
                    audio_stall::run(
                        &capture_rx.audio,
                        &MAC_AUDIO_RESTARTING,
                        Instant::now,
                        || {
                            audio_state.is_cancelled()
                                || audio_stopped.load(std::sync::atomic::Ordering::Acquire)
                        },
                        move || {
                            let (capture, outputs) = ScreenCapture::start_audio_cancellable(
                                config.display_id,
                                &restart_stop,
                                // Starting waits for a coreaudiod that is still coming up.
                                Instant::now() + Duration::from_secs(10),
                            )?;
                            let capture = MacStandInCapture { _capture: capture };
                            Ok::<_, crate::capture_macos::CaptureError>((capture, outputs.audio))
                        },
                        |event| {
                            // The capture callback puts nothing else into the audio queue.
                            let CaptureEvent::Audio {
                                pcm_f32_le,
                                captured_at,
                            } = event
                            else {
                                return true;
                            };
                            if !audio_ready.load(std::sync::atomic::Ordering::Acquire) {
                                return true;
                            }
                            slot.publish(captured_at, pcm_f32_le, Instant::now());
                            !matches!(
                                audio_sender.try_send(MediaEvent::MacAudio(Arc::clone(&slot))),
                                Err(mpsc::TrySendError::Disconnected(_))
                            )
                        },
                    );
                })?;
            let mut awaiting_keyframe = true;
            // ScreenCaptureKit delivers a pixel buffer only when the picture changed, and the
            // capture layer reads no dirty rects from it, so every surface counts as a change
            // and the gate only has to time the still screen.
            let mut gate = idle_gate::IdleGate::new(None);
            let mut last_surface: Option<crate::capture_macos::SurfaceFrame> = None;
            let deadline = Instant::now() + Duration::from_secs(15);
            let result = (|| {
                while !state.is_cancelled() {
                    if awaiting_keyframe && Instant::now() >= deadline {
                        return Err(SessionError::Io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "macOS pipeline keyframe deadline expired",
                        )));
                    }
                    if let Some(error) = capture_rx.terminal.get() {
                        return Err(SessionError::Io(io::Error::other(error)));
                    }
                    let refresh = state
                        .refresh
                        .swap(false, std::sync::atomic::Ordering::AcqRel);
                    let now = Instant::now();
                    if let Some(frame) = capture_rx.surface.take() {
                        if gate.changed(now) {
                            encoder.force_key_frame()?;
                        }
                        state.set_idle_since(gate.idle_since());
                        last_surface = Some(frame.clone());
                        encoder.submit_surface(frame)?;
                    } else if let Some(frame) = &last_surface {
                        if gate.unchanged(now, !awaiting_keyframe, refresh) {
                            state.set_idle_since(gate.idle_since());
                            encoder.submit_surface(frame.repeated(now))?;
                        }
                    }
                    state.flush_controls(&encoder.sender)?;
                    let mut progressed = false;
                    // One packet at a time preserves compressed output order and
                    // bounds pending memory even if the session receiver stalls.
                    match encoded_rx.try_recv() {
                        Ok(Ok(frame)) => {
                            progressed = true;
                            if awaiting_keyframe && !frame.is_key_frame {
                                continue;
                            }
                            if awaiting_keyframe {
                                awaiting_keyframe = false;
                                audio_allowed.store(true, std::sync::atomic::Ordering::Release);
                                *state.ready.lock().expect("media readiness poisoned") =
                                    Some(Ok(()));
                            }
                            if let Some(trace) = host_trace::enabled() {
                                trace.record(host_trace::Record {
                                    event: 21,
                                    value: trace.time(frame.callback_at),
                                    ..Default::default()
                                });
                            }
                            if !state.publish(
                                sender,
                                MediaEvent::Video(VideoFrame {
                                    data: frame.data,
                                    is_key_frame: frame.is_key_frame,
                                    capture_at: frame.capture_at,
                                    encode_started_at: frame.encode_started_at,
                                    encode_completed_at: frame.encode_completed_at,
                                }),
                            ) {
                                return Ok(());
                            }
                        }
                        Ok(Err(error)) => return Err(SessionError::from(error)),
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => {
                            return Err(SessionError::MediaStopped)
                        }
                    }
                    match capture_rx.video.try_recv() {
                        Ok(CaptureEvent::Video(frame)) => {
                            progressed = true;
                            if !submit_capture_frame(&encoder.sender, frame) {
                                return Err(SessionError::MediaStopped);
                            }
                        }
                        Ok(CaptureEvent::Stopped(error)) => {
                            return Err(SessionError::Io(io::Error::other(error)));
                        }
                        // Audio is routed to its own queue by the capture callback.
                        Ok(CaptureEvent::Audio { .. }) => {}
                        Err(mpsc::TryRecvError::Empty) => {}
                        Err(mpsc::TryRecvError::Disconnected) => {
                            return Err(SessionError::MediaStopped)
                        }
                    }
                    if !progressed {
                        let backstop = Duration::from_secs(1);
                        let wait = gate.next_due(!awaiting_keyframe).map_or(backstop, |at| {
                            at.saturating_duration_since(Instant::now()).min(backstop)
                        });
                        capture_rx.wakeup.wait(wait);
                    }
                }
                Ok(())
            })();
            audio_stop.store(true, std::sync::atomic::Ordering::Release);
            if audio.join().is_err() {
                warn!("macOS audio worker panicked");
            }
            // Release native output backpressure before stopping its producer.
            // No bridge spawn can fail after capture/encoder initialization.
            drop(encoded_rx);
            state.encoder.lock().expect("media encoder poisoned").take();
            drop(encoder);
            if let Some(error) = capture_rx.terminal.get() {
                return Err(SessionError::Io(io::Error::other(error)));
            }
            result
        })?;
        Ok(Box::new(handle))
    }
}

#[cfg(target_os = "macos")]
fn submit_capture_frame(
    sender: &SyncSender<crate::encode_vt::Command>,
    frame: CaptureFrame,
) -> bool {
    match sender.try_send(crate::encode_vt::Command::Frame(frame)) {
        Ok(()) | Err(mpsc::TrySendError::Full(_)) => true,
        Err(mpsc::TrySendError::Disconnected(_)) => false,
    }
}

#[cfg(target_os = "macos")]
impl MediaHandle for MacMediaHandle {
    fn codec(&self) -> StreamCodecPreference {
        self.state
            .encoder
            .lock()
            .expect("media encoder poisoned")
            .as_ref()
            .map(|encoder| match encoder.info().codec {
                VtCodec::Hevc => StreamCodecPreference::Hevc,
                VtCodec::H264 => StreamCodecPreference::H264,
            })
            .unwrap_or(StreamCodecPreference::Auto)
    }

    fn idle_since(&self) -> Option<Instant> {
        *self
            .state
            .idle_since
            .lock()
            .expect("media idle state poisoned")
    }

    fn readiness(&self) -> Option<Result<(), String>> {
        self.state
            .ready
            .lock()
            .expect("media readiness poisoned")
            .clone()
    }

    fn force_key_frame(&self) -> Result<(), SessionError> {
        if self.state.is_cancelled() {
            return Err(SessionError::MediaStopped);
        }
        if let Some(encoder) = self
            .state
            .encoder
            .lock()
            .map_err(|_| SessionError::MediaStopped)?
            .as_ref()
        {
            encoder.force_key_frame()?;
            self.state
                .refresh
                .store(true, std::sync::atomic::Ordering::Release);
            self.wake();
            return Ok(());
        }
        self.state
            .controls
            .lock()
            .map_err(|_| SessionError::MediaStopped)?
            .force_key_frame = true;
        self.wake();
        Ok(())
    }

    fn update_bitrate(&self, bitrate: u32) -> Result<(), SessionError> {
        if self.state.is_cancelled() {
            return Err(SessionError::MediaStopped);
        }
        let encoder = self
            .state
            .encoder
            .lock()
            .map_err(|_| SessionError::MediaStopped)?
            .clone();
        if let Some(encoder) = encoder {
            let clamped = crate::encode_vt::clamp_bitrate(bitrate);
            if clamped != bitrate {
                return Err(SessionError::Io(io::Error::other(format!(
                    "requested bitrate {bitrate}, applied {clamped}"
                ))));
            }
            // Dispatch asynchronously to the VideoToolbox worker so the host
            // TCP control loop never stalls on encoder backpressure while holding
            // `pipeline.lock()`.
            encoder.update_bitrate(bitrate)?;
            return Ok(());
        }
        self.state
            .controls
            .lock()
            .map_err(|_| SessionError::MediaStopped)?
            .bitrate = Some(bitrate);
        self.wake();
        Ok(())
    }

    fn stop(&mut self) {
        self.state
            .cancelled
            .store(true, std::sync::atomic::Ordering::Release);
        self.wake();
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                warn!("macOS media worker panicked");
            }
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for MacMediaHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mac_media_tests {
    use super::*;
    use crate::encode_vt::Command;

    #[test]
    fn audio_fifo_preserves_packets_and_deadlines_signal_discontinuity() {
        let slot = MacAudioSlot::default();
        let now = Instant::now();
        slot.publish(now, vec![1; 8], now);
        slot.publish(now, vec![2; 16], now);
        assert_eq!(slot.take(now), Some(vec![1; 8]));
        assert_eq!(slot.take(now), Some(vec![2; 16]));
        assert_eq!(slot.skipped.swap(0, Ordering::Relaxed), 0);
        slot.publish(now, vec![3; 8], now);
        assert_eq!(
            slot.take(now + MacAudioSlot::DEADLINE + Duration::from_nanos(1)),
            None
        );
        assert_eq!(slot.skipped.load(Ordering::Relaxed), 1);
        assert!(slot.take(now).is_none());
    }

    #[test]
    fn readiness_is_nonblocking_and_distinguishes_failure_from_ready() {
        let (output, _receiver) = mpsc::sync_channel(1);
        let (release, wait) = mpsc::channel();
        let (reported, report) = mpsc::channel();
        let mut handle = MacMediaHandle::spawn(output, move |state, _| {
            wait.recv_timeout(BOUND).unwrap();
            *state.ready.lock().unwrap() = Some(Ok(()));
            reported.send(()).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(handle.readiness(), None);
        release.send(()).unwrap();
        report.recv_timeout(BOUND).unwrap();
        assert_eq!(handle.readiness(), Some(Ok(())));
        handle.stop();
    }

    #[test]
    fn mac_recovery_preserves_negotiated_cursor_capabilities() {
        struct RecordingSource(Mutex<Vec<Capabilities>>);
        impl MediaSource for RecordingSource {
            fn start_with_capabilities(
                &self,
                _: SyncSender<MediaEvent>,
                peer: Capabilities,
            ) -> Result<Box<dyn MediaHandle>, SessionError> {
                self.0.lock().unwrap().push(peer);
                Err(SessionError::MediaStopped)
            }
        }
        let peer = Capabilities::CURSOR_SHAPE | Capabilities::CURSOR_METADATA;
        let source = RecordingSource(Mutex::new(Vec::new()));
        let mut recovery = MacRecoveryBudget {
            peer_capabilities: peer,
            ..Default::default()
        };
        for _ in 0..2 {
            let (sender, _receiver) = mpsc::sync_channel(1);
            assert!(recovery.start(&source, sender).is_err());
        }
        assert_eq!(*source.0.lock().unwrap(), [peer, peer]);
    }

    #[test]
    fn failing_media_source_has_a_finite_recovery_budget() {
        struct FailingSource(std::sync::atomic::AtomicUsize);
        impl MediaSource for FailingSource {
            fn start_with_capabilities(
                &self,
                _: SyncSender<MediaEvent>,
                _peer: Capabilities,
            ) -> Result<Box<dyn MediaHandle>, SessionError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(SessionError::MediaStopped)
            }
        }
        let source = FailingSource(std::sync::atomic::AtomicUsize::new(0));
        let mut recovery = MacRecoveryBudget::default();
        for _ in 0..4 {
            let (sender, _receiver) = mpsc::sync_channel(1);
            assert!(recovery.start(&source, sender).is_err());
        }
        assert_eq!(source.0.load(Ordering::Relaxed), 2);

        let now = Instant::now();
        let mut recovery = MacRecoveryBudget::default();
        let (sender, _receiver) = mpsc::sync_channel(1);
        assert!(recovery.start(&source, sender).is_err());
        recovery.ready(now);
        recovery.observe_health(
            now + MacRecoveryBudget::HEALTHY_INTERVAL - Duration::from_nanos(1),
            false,
        );
        assert_eq!(
            recovery.attempts, 1,
            "readiness alone must not reset attempts"
        );
        recovery.observe_health(now + MacRecoveryBudget::HEALTHY_INTERVAL, false);
        assert_eq!(recovery.attempts, 0);
        for _ in 0..3 {
            let (sender, _receiver) = mpsc::sync_channel(1);
            assert!(recovery.start(&source, sender).is_err());
        }
        assert_eq!(
            source.0.load(Ordering::Relaxed),
            5,
            "healthy recovery permits two new attempts, not three"
        );

        recovery.ready(now);
        recovery.observe_health(now + Duration::from_secs(1), true);
        recovery.observe_health(now + MacRecoveryBudget::HEALTHY_INTERVAL, false);
        assert_eq!(
            recovery.attempts, 2,
            "a failure interrupts the healthy interval"
        );
    }

    const BOUND: Duration = Duration::from_secs(2);

    #[test]
    fn pending_startup_accepts_coalesced_controls_and_stop_joins() {
        // Given: the production owner-worker protocol with a native callback
        // that never arrives. The non-Send resource stays inside that owner.
        let (output, _receiver) = mpsc::sync_channel(1);
        let (entered_tx, entered) = mpsc::channel();
        let (exited_tx, exited) = mpsc::channel();
        let handle = MacMediaHandle::spawn(output, move |state, _| {
            let resource = std::rc::Rc::new(());
            entered_tx.send(()).unwrap();
            while !state.is_cancelled() {
                thread::park();
            }
            drop(resource);
            exited_tx.send(()).unwrap();
            Ok(())
        })
        .unwrap();
        entered.recv_timeout(BOUND).unwrap();
        // When: controls arrive during startup, followed by disconnect.
        for bitrate in 1..=10_000 {
            handle.force_key_frame().unwrap();
            handle.update_bitrate(bitrate).unwrap();
        }
        {
            let controls = handle.state.controls.lock().unwrap();
            assert!(controls.force_key_frame);
            assert_eq!(controls.bitrate, Some(10_000));
        }
        let (done_tx, done) = mpsc::channel();
        let stopper = thread::spawn(move || {
            let mut handle = handle;
            handle.stop();
            assert!(matches!(
                handle.force_key_frame(),
                Err(SessionError::MediaStopped)
            ));
            handle.stop(); // Idempotent, including subsequent Drop.
            done_tx.send(()).unwrap();
        });
        // Then: stop owns the join and does not require a native callback.
        let stopped = done.recv_timeout(BOUND);
        assert_eq!(exited.recv_timeout(BOUND), Ok(()));
        stopper.join().unwrap();
        assert_eq!(stopped, Ok(()));
    }

    #[test]
    fn full_output_stop_joins_before_receiver_is_released() {
        // Given: full output with its receiver intentionally retained.
        let (output, receiver) = mpsc::sync_channel(1);
        output.send(MediaEvent::Audio(vec![1])).unwrap();
        let (entered_tx, entered) = mpsc::channel();
        let handle = MacMediaHandle::spawn(output, move |state, sender| {
            entered_tx.send(()).unwrap();
            state.publish(sender, MediaEvent::Audio(vec![2]));
            Ok(())
        })
        .unwrap();
        entered.recv_timeout(BOUND).unwrap();
        let (done_tx, done) = mpsc::channel();
        // When: disconnect while the worker forwards to the full queue.
        let stopper = thread::spawn(move || {
            let mut handle = handle;
            handle.stop();
            done_tx.send(()).unwrap();
        });
        let stopped = done.recv_timeout(BOUND);
        drop(receiver); // Rescue a blocking-send regression before asserting.
        stopper.join().unwrap();
        // Then: output backpressure did not prevent owned shutdown.
        assert_eq!(stopped, Ok(()), "full output blocked media stop");
    }

    #[test]
    fn startup_controls_survive_full_encoder_queue_and_deliver_latest_bitrate() {
        // Given: startup pending and the actual encoder command queue full.
        let (output, _receiver) = mpsc::sync_channel(1);
        let (commands, receiver) = mpsc::sync_channel(2);
        commands.send(Command::UpdateBitrate(1)).unwrap();
        commands.send(Command::UpdateBitrate(2)).unwrap();
        let (resume_tx, resume) = mpsc::channel();
        let (full_tx, full) = mpsc::channel();
        let (drained_tx, drained) = mpsc::channel();
        let (delivered_tx, delivered) = mpsc::channel();
        let mut handle = MacMediaHandle::spawn(output, move |state, _| {
            resume.recv_timeout(BOUND).unwrap();
            state.flush_controls(&commands)?;
            full_tx.send(()).unwrap();
            drained.recv_timeout(BOUND).unwrap();
            state.flush_controls(&commands)?;
            delivered_tx.send(()).unwrap();
            Ok(())
        })
        .unwrap();
        // When: repeated controls are queued before startup completes.
        for bitrate in 3..=10_000 {
            handle.force_key_frame().unwrap();
            handle.update_bitrate(bitrate).unwrap();
        }
        resume_tx.send(()).unwrap();
        full.recv_timeout(BOUND).unwrap();
        assert!(matches!(
            receiver.recv_timeout(BOUND),
            Ok(Command::UpdateBitrate(1))
        ));
        assert!(matches!(
            receiver.recv_timeout(BOUND),
            Ok(Command::UpdateBitrate(2))
        ));
        drained_tx.send(()).unwrap();
        delivered.recv_timeout(BOUND).unwrap();
        // Then: overload retained exactly one keyframe and the latest bitrate.
        assert!(matches!(
            receiver.recv_timeout(BOUND),
            Ok(Command::ForceKeyFrame)
        ));
        assert!(matches!(
            receiver.recv_timeout(BOUND),
            Ok(Command::UpdateBitrate(10_000))
        ));
        handle.stop();
    }

    #[test]
    fn startup_permission_error_is_forwarded_as_media_error() {
        // Given: the native boundary rejects Screen Recording permission.
        let (output, receiver) = mpsc::sync_channel(1);
        let mut handle = MacMediaHandle::spawn(output, |_, _| {
            Err(crate::capture_macos::CaptureError::PermissionDenied.into())
        })
        .unwrap();
        // When: observe startup through the same session output protocol.
        let event = receiver.recv_timeout(BOUND).unwrap();
        handle.stop();
        // Then: a failure is emitted, not a synthetic desktop frame.
        assert!(matches!(event, MediaEvent::Error(_)));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
    }
}

#[cfg(test)]
#[derive(Clone)]
struct SyntheticMediaSource {
    frame_count: u32,
    restart_starts: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
struct SyntheticMediaHandle(Option<thread::JoinHandle<()>>);

#[cfg(test)]
impl MediaSource for SyntheticMediaSource {
    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        _peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        self.restart_starts.fetch_add(1, Ordering::SeqCst);
        let count = self.frame_count;
        let producer = thread::spawn(move || {
            for index in 0..count {
                let capture_at = Instant::now();
                let encode_started_at = Instant::now();
                let mut data = Vec::new();
                let nalu = [0x26, 0x01, index as u8];
                data.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
                data.extend_from_slice(&nalu);
                let frame = VideoFrame {
                    data,
                    is_key_frame: index == 0,
                    capture_at,
                    encode_started_at,
                    encode_completed_at: Instant::now(),
                };
                if sender.send(MediaEvent::Video(frame)).is_err() {
                    break;
                }
            }
        });
        Ok(Box::new(SyntheticMediaHandle(Some(producer))))
    }
}

#[cfg(test)]
impl MediaHandle for SyntheticMediaHandle {
    fn force_key_frame(&self) -> Result<(), SessionError> {
        Ok(())
    }

    fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(producer) = self.0.take() {
            producer.join().unwrap();
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos", test))]
#[path = "idle_gate.rs"]
mod idle_gate;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos", test))]
#[path = "native_pipeline.rs"]
pub(crate) mod native_pipeline;

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn native_media_error<T>(
    handoff: &native_pipeline::Handoff<T>,
    sender: &SyncSender<MediaEvent>,
    error: String,
) {
    // Never block a failing worker behind compressed output. Cancellation wakes
    // its sibling before reporting; a full queue is logged, not waited upon.
    handoff.stop();
    warn!(%error, "Native media pipeline stopped");
    match sender.try_send(MediaEvent::Error(error)) {
        Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => {}
        Err(mpsc::TrySendError::Full(_)) => {
            warn!("Native media error notification could not enter the full media queue");
        }
    }
}

/// `MAHO_PIPELINE=cpu` forces the CPU capture/convert/encode path; anything
/// else (including unset) selects the GPU zero-copy pipeline, which itself
/// falls back to the CPU path when GPU initialization fails.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn gpu_pipeline_requested() -> bool {
    !std::env::var("MAHO_PIPELINE").is_ok_and(|value| value.trim().eq_ignore_ascii_case("cpu"))
}

#[cfg(target_os = "linux")]
fn select_linux_source(cpu: LinuxMediaSource) -> Arc<dyn MediaSource> {
    if gpu_pipeline_requested() {
        media_gpu_linux::gpu_source(cpu)
    } else {
        Arc::new(cpu)
    }
}

#[cfg(target_os = "windows")]
fn select_windows_source(
    cpu: WindowsMediaSource,
    target: Option<(u32, u32)>,
    preference: StreamCodecPreference,
) -> Arc<dyn MediaSource> {
    if gpu_pipeline_requested() {
        let codec = if preference == StreamCodecPreference::H264 {
            VideoCodec::H264
        } else {
            VideoCodec::Hevc
        };
        media_gpu_windows::gpu_source_with_options(cpu, target, codec)
    } else {
        Arc::new(cpu)
    }
}

#[cfg(target_os = "windows")]
#[path = "media_gpu_windows.rs"]
mod media_gpu_windows;

#[cfg(target_os = "linux")]
#[path = "linux_capture_pipeline.rs"]
pub(crate) mod linux_capture_pipeline;
#[cfg(target_os = "linux")]
#[path = "media_gpu_linux.rs"]
mod media_gpu_linux;

#[cfg(target_os = "windows")]
#[derive(Clone)]
struct WindowsMediaSource {
    display_index: usize,
    fps: u32,
    width: u32,
    height: u32,
    bitrate: u32,
    codec: VideoCodec,
    capture_audio: bool,
    /// Captured display origin in virtual-desktop physical pixels. `GetCursorInfo`
    /// reports virtual-desktop coordinates, so this offset must be subtracted
    /// before normalizing against the captured display.
    desktop_x: i32,
    desktop_y: i32,
}

#[cfg(target_os = "windows")]
use crate::windows_logic::freshness::RawFrame as WindowsRawFrame;

#[cfg(target_os = "windows")]
pub(super) mod display_power {
    const ES_CONTINUOUS: u32 = 0x8000_0000;
    const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
    const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetThreadExecutionState(es_flags: u32) -> u32;
    }

    /// Keeps the console display (and system) awake while a streaming session
    /// is active — DXGI Desktop Duplication produces no frames while the panel
    /// is in DPMS sleep, which would leave clients with a black canvas.
    pub fn set_keep_awake(enabled: bool) {
        unsafe {
            let flags = if enabled {
                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
            } else {
                ES_CONTINUOUS
            };
            SetThreadExecutionState(flags);
        }
    }
}

#[cfg(target_os = "windows")]
pub(super) mod cursor_jiggle {
    #[repr(C)]
    #[derive(Default)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn GetCursorPos(point: *mut Point) -> i32;
        fn SetCursorPos(x: i32, y: i32) -> i32;
    }

    /// Nudges the cursor by one pixel (alternating direction). Pointer updates
    /// force DWM to compose a frame even on an otherwise static desktop, which
    /// unblocks Desktop Duplication before the first frame ever arrives. Only
    /// called while no frame has been captured yet, so active sessions are
    /// never disturbed.
    pub fn nudge(odd: bool) {
        unsafe {
            let mut point = Point::default();
            if GetCursorPos(&mut point) != 0 {
                let dx = if odd { 1 } else { -1 };
                SetCursorPos(point.x + dx, point.y);
            }
        }
    }
}

#[cfg(target_os = "windows")]
struct WindowsSessionEncoder {
    encoder: MediaFoundationEncoder,
    /// `(width << 32) | height` of the newest captured frame, reported by the
    /// capture worker so a desktop resolution change can be adopted instead
    /// of failing every subsequent frame with a size mismatch.
    frame_dims: Arc<AtomicU64>,
}

#[cfg(target_os = "windows")]
impl native_pipeline::Encoder<WindowsRawFrame> for WindowsSessionEncoder {
    type Output = VideoFrame;
    type Error = String;

    fn selected(&mut self, frame: &WindowsRawFrame) {
        if let Some(trace) = host_trace::enabled() {
            trace.record(host_trace::Record {
                event: 19,
                frame: frame.capture_id,
                value: trace.time(frame.published_at),
                repeat: frame.repeat,
                ..Default::default()
            });
        }
    }

    fn force_keyframe(&mut self) {
        self.encoder.force_key_frame();
    }

    fn bitrate(&mut self, bitrate: u32) -> Result<Vec<VideoFrame>, String> {
        self.encoder
            .update_bitrate(bitrate)
            .map_err(|error| format!("mf bitrate: {error}"))?;
        Ok(Vec::new())
    }

    fn encode(&mut self, frame: WindowsRawFrame) -> Result<Vec<VideoFrame>, String> {
        let trace = host_trace::enabled();
        if let Some(trace) = trace {
            let (content, residence) = frame.ages(Instant::now());
            for (event, value) in [
                (14, trace.time(frame.captured_at)),
                (15, u64::try_from(content.as_micros()).unwrap_or(u64::MAX)),
                (16, u64::try_from(residence.as_micros()).unwrap_or(u64::MAX)),
                (17, trace.time(frame.published_at)),
                (
                    18,
                    u64::try_from(frame.conversion.as_micros()).unwrap_or(u64::MAX),
                ),
            ] {
                trace.record(host_trace::Record {
                    event,
                    frame: frame.capture_id,
                    value,
                    repeat: frame.repeat,
                    ..Default::default()
                });
            }
        }
        let started = trace.map(|_| Instant::now());
        if frame.nv12.len() != self.encoder.frame_bytes() {
            use std::sync::atomic::Ordering;
            let dims = self.frame_dims.load(Ordering::Relaxed);
            let (width, height) = ((dims >> 32) as u32, dims as u32);
            let resized = crate::encode_windows::nv12_len(width, height)
                .map_err(|error| format!("mf encode: {error}"))?;
            if (width, height) == self.encoder.dimensions() || resized != frame.nv12.len() {
                // The frame matches neither the current nor the reported
                // mode: a stale pre-resize keepalive. Skip it instead of
                // killing the encoder worker.
                return Ok(Vec::new());
            }
            self.encoder
                .reconfigure(width, height)
                .map_err(|error| format!("mf resize: {error}"))?;
        }
        let result = self.encoder.encode_nv12(&frame.nv12, frame.captured_at);
        if let Ok(buf) = Arc::try_unwrap(frame.nv12) {
            crate::buffer_pool::bgra_buffer_pool().recycle(buf);
        }
        if let (Some(trace), Some(started)) = (trace, started) {
            trace.record(host_trace::Record {
                event: 40,
                frame: frame.capture_id,
                value: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                repeat: frame.repeat,
                ..Default::default()
            });
        }
        result
            .map(|frames| {
                frames
                    .into_iter()
                    .map(|encoded| VideoFrame {
                        data: encoded.data,
                        is_key_frame: encoded.is_key_frame,
                        capture_at: encoded.capture_at,
                        encode_started_at: encoded.encode_started_at,
                        encode_completed_at: encoded.encode_completed_at,
                    })
                    .collect()
            })
            .map_err(|error| format!("mf encode: {error}"))
    }
}

#[cfg(target_os = "windows")]
fn spawn_windows_cursor<T: Send + 'static>(
    workers: &mut native_pipeline::Workers<T>,
    sender: SyncSender<MediaEvent>,
    source: &WindowsMediaSource,
) -> io::Result<()> {
    let origin_x = source.desktop_x;
    let origin_y = source.desktop_y;
    let mon_w = source.width;
    let mon_h = source.height;
    workers.spawn("maho-win-cursor", false, move |handoff| {
        let mut capture = crate::cursor::WindowsCursor::default();
        let mut previous = None;
        let mut pending_shape = None;
        while !handoff.is_stopped() {
            let started = Instant::now();
            let (cursor, shape_id, shape) = capture.sample(origin_x, origin_y, mon_w, mon_h);
            if shape.is_some() {
                pending_shape = shape;
            }
            let current = (cursor.x, cursor.y, cursor.cursor_type, shape_id);
            if previous != Some(current) || pending_shape.is_some() {
                match sender.try_send(MediaEvent::Cursor(cursor, shape_id, pending_shape.take())) {
                    Ok(()) => previous = Some(current),
                    Err(mpsc::TrySendError::Full(MediaEvent::Cursor(_, _, shape))) => {
                        pending_shape = shape
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => break,
                    Err(_) => unreachable!(),
                }
            }
            handoff.pace_until(started + Duration::from_nanos(1_000_000_000 / 240));
        }
    })
}

#[cfg(target_os = "windows")]
impl MediaSource for WindowsMediaSource {
    fn supports_cpu_scaling(&self) -> bool {
        false
    }

    fn output_target(&self) -> Option<TargetDisplay> {
        WindowsCapture::selected_output_metadata(self.display_index)
            .ok()
            .map(|meta| TargetDisplay {
                x: meta.desktop_x,
                y: meta.desktop_y,
                width: meta.pixel_width,
                height: meta.pixel_height,
            })
    }

    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        use std::sync::atomic::{AtomicU64, Ordering};

        let (codec_tx, codec_rx) = mpsc::sync_channel(1);
        let mut workers = native_pipeline::Workers::<WindowsRawFrame>::new();
        let keepalive = windows_idle_keepalive(peer);
        let frame_dims = Arc::new(AtomicU64::new(
            (u64::from(self.width) << 32) | u64::from(self.height),
        ));
        {
            let sender = sender.clone();
            let frame_dims = Arc::clone(&frame_dims);
            let display_index = self.display_index;
            let fps = self.fps.max(1);
            workers.spawn("maho-win-capture", true, move |handoff| {
                // SetThreadExecutionState is per-thread. Reset it on this same
                // owning thread on every exit, including initialization failure.
                struct KeepAwake;
                impl Drop for KeepAwake {
                    fn drop(&mut self) {
                        display_power::set_keep_awake(false);
                    }
                }
                display_power::set_keep_awake(true);
                let _awake = KeepAwake;
                let interval = Duration::from_micros(1_000_000 / u64::from(fps));
                let mut capture =
                    match WindowsCapture::new(display_index, Duration::from_millis(33)) {
                        Ok(capture) => capture,
                        Err(error) => {
                            native_media_error(&handoff, &sender, format!("dxgi init: {error}"));
                            return;
                        }
                    };
                // Shares the immutable NV12 allocation with the encoder.
                // Repeats retain the real original capture instant.
                let mut pump = idle_gate::FramePump::<WindowsRawFrame>::new(keepalive);
                // The first picture of a (re)opened duplication always counts as changed.
                let mut resync = true;
                let mut persistent_nv12: Option<(u32, u32, Arc<Vec<u8>>)> = None;
                let mut dirty_rects: Vec<(u32, u32, u32, u32)> = Vec::new();
                let mut capture_id = 0_u64;
                let mut consecutive_failures = 0_u32;
                let mut jiggle_flip = false;
                let mut last_jiggle = Instant::now() - Duration::from_millis(700);
                while !handoff.is_stopped() {
                    let started = Instant::now();
                    if let Some(trace) = host_trace::enabled() {
                        trace.record(host_trace::Record {
                            event: 9,
                            frame: capture_id + 1,
                            ..Default::default()
                        });
                    }
                    match capture.acquire_next_frame(Duration::from_millis(33)) {
                        Ok(frame) if dxgi_unchanged(resync, frame.presentation_counter) => {
                            consecutive_failures = 0;
                            if !pump.unchanged(&handoff, Instant::now(), |last| {
                                last.repeated(Instant::now())
                            }) {
                                break;
                            }
                        }
                        Ok(frame) => {
                            resync = false;
                            consecutive_failures = 0;
                            frame_dims.store(
                                (u64::from(frame.width) << 32) | u64::from(frame.height),
                                Ordering::Relaxed,
                            );
                            if let Some(trace) = host_trace::enabled() {
                                trace.record(host_trace::Record {
                                    event: 10,
                                    frame: capture_id + 1,
                                    value: trace.time(started),
                                    ..Default::default()
                                });
                            }
                            let captured_at = Instant::now();
                            // Drop the pump's Arc before Arc::make_mut so the
                            // persistent NV12 buffer is mutated in place with
                            // zero allocation whenever the encoder is caught up.
                            pump.release();
                            dirty_rects.clear();
                            dirty_rects
                                .reserve(frame.dirty_regions.len() + frame.move_regions.len());
                            for rect in &frame.dirty_regions {
                                dirty_rects.push((rect.x, rect.y, rect.width, rect.height));
                            }
                            for mv in &frame.move_regions {
                                dirty_rects.push((
                                    mv.destination.x,
                                    mv.destination.y,
                                    mv.destination.width,
                                    mv.destination.height,
                                ));
                            }
                            let nv12 = match bgra_to_nv12_persistent(
                                frame.width,
                                frame.height,
                                &frame.bgra,
                                frame.stride as usize,
                                &dirty_rects,
                                &mut persistent_nv12,
                            ) {
                                Ok(nv12) => nv12,
                                Err(error) => {
                                    native_media_error(
                                        &handoff,
                                        &sender,
                                        format!("nv12 conversion: {error}"),
                                    );
                                    return;
                                }
                            };
                            capture_id += 1;
                            let published_at = Instant::now();
                            let raw = WindowsRawFrame {
                                nv12,
                                captured_at,
                                published_at,
                                capture_id,
                                repeat: false,
                                conversion: published_at.saturating_duration_since(captured_at),
                            };
                            if let Some(trace) = host_trace::enabled() {
                                trace.record(host_trace::Record {
                                    event: 11,
                                    frame: capture_id,
                                    value: trace.time(captured_at),
                                    ..Default::default()
                                });
                                trace.record(host_trace::Record {
                                    event: 12,
                                    frame: capture_id,
                                    value: trace.time(published_at),
                                    ..Default::default()
                                });
                            }
                            if !pump.changed(&handoff, raw, started) {
                                break;
                            }
                        }
                        Err(CaptureError::Timeout) => {
                            if (!handoff.keyframe_emitted() || pump.last().is_none())
                                && last_jiggle.elapsed() >= Duration::from_millis(300)
                            {
                                last_jiggle = started;
                                jiggle_flip = !jiggle_flip;
                                cursor_jiggle::nudge(jiggle_flip);
                            }
                            if !pump.unchanged(&handoff, Instant::now(), |last| {
                                if let Some(trace) = host_trace::enabled() {
                                    trace.record(host_trace::Record {
                                        event: 13,
                                        frame: last.capture_id,
                                        value: trace.time(last.captured_at),
                                        ..Default::default()
                                    });
                                }
                                last.repeated(Instant::now())
                            }) {
                                break;
                            }
                        }
                        Err(error) => {
                            use crate::windows_session::{capture_recovery, CaptureRecovery};

                            let failure = capture_failure_from_label(match &error {
                                CaptureError::AccessLost => "access_lost",
                                CaptureError::AccessDenied => "access_denied",
                                CaptureError::RefreshFailure => "refresh_failure",
                                _ => "capture",
                            });
                            warn!(%error, consecutive_failures, "DXGI capture interrupted");
                            while !handoff.is_stopped() {
                                match capture_recovery(failure, consecutive_failures) {
                                    CaptureRecovery::Reacquire(delay) => {
                                        thread::sleep(delay);
                                        if handoff.is_stopped() {
                                            break;
                                        }
                                        let rebuilt = WindowsCapture::new(
                                            display_index,
                                            Duration::from_millis(33),
                                        );
                                        consecutive_failures =
                                            consecutive_failures.saturating_add(1);
                                        match rebuilt {
                                            Ok(rebuilt) => {
                                                capture = rebuilt;
                                                // Changes made meanwhile are in no dirty rect.
                                                resync = true;
                                                persistent_nv12 = None;
                                                break;
                                            }
                                            Err(error) => {
                                                warn!(%error, consecutive_failures, "DXGI reacquire failed");
                                            }
                                        }
                                    }
                                    CaptureRecovery::Abort => {
                                        native_media_error(
                                            &handoff,
                                            &sender,
                                            format!("dxgi: {error}"),
                                        );
                                        return;
                                    }
                                }
                            }
                            continue;
                        }
                    }
                    handoff.pace_until(started + interval);
                }
            })?;
        }
        if self.capture_audio {
            let sender = sender.clone();
            workers.spawn("maho-win-audio", false, move |handoff| {
                let mut capture =
                    match crate::audio_windows::WindowsAudioCapture::new() {
                        Ok(capture) => capture,
                        Err(error) => {
                            tracing::warn!(%error, "Windows audio loopback unavailable; continuing without audio");
                            return;
                        }
                    };
                info!("Windows audio loopback started");
                while !handoff.is_stopped() {
                    let pcm = capture.poll();
                    if pcm.is_empty() {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    let _ = sender.send(MediaEvent::TimedAudio { pcm, captured_at: Instant::now() });
                }
            })?;
        }
        let config = EncoderConfig {
            width: self.width,
            height: self.height,
            bitrate: self.bitrate,
            fps: self.fps.max(1),
            keyframe_interval: 0,
            preferred_codec: self.codec,
        };
        let cursor_sender = sender.clone();
        workers.spawn("maho-win-encode", true, move |handoff| {
            let frame_dims = Arc::clone(&frame_dims);
            let result = native_pipeline::run_encoder(
                &handoff,
                || {
                    MediaFoundationEncoder::new(config)
                        .map(|encoder| {
                            let _ = codec_tx.send(match encoder.codec() {
                                VideoCodec::Hevc => StreamCodecPreference::Hevc,
                                VideoCodec::H264 => StreamCodecPreference::H264,
                            });
                            WindowsSessionEncoder {
                                encoder,
                                frame_dims,
                            }
                        })
                        .map_err(|error| format!("mf init: {error}"))
                },
                |frame| {
                    let is_key = frame.is_key_frame;
                    let trace = host_trace::enabled();
                    let started = trace.map(|_| Instant::now());
                    if let Some(trace) = trace {
                        trace.record(host_trace::Record {
                            event: 23,
                            keyframe: is_key,
                            size: frame.data.len(),
                            ..Default::default()
                        });
                    }
                    let sent = sender.send(MediaEvent::Video(frame)).is_ok();
                    if let (Some(trace), Some(started)) = (trace, started) {
                        trace.record(host_trace::Record {
                            event: 24,
                            keyframe: is_key,
                            value: u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                            repeat: !sent,
                            ..Default::default()
                        });
                    }
                    if sent && is_key {
                        handoff.mark_keyframe_emitted();
                    }
                    sent
                },
            );
            if let Err(error) = result {
                native_media_error(&handoff, &sender, error);
            }
        })?;
        spawn_windows_cursor(&mut workers, cursor_sender, self)?;
        workers.handoff.activate();
        let codec = codec_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| SessionError::MediaStopped)?;
        Ok(Box::new(WindowsMediaHandle { workers, codec }))
    }
}

/// See [`idle_gate::LEGACY_KEEPALIVE`].
#[cfg(target_os = "windows")]
fn windows_idle_keepalive(peer: Capabilities) -> Option<Duration> {
    (!peer.contains(Capabilities::DIRECT_PATH_ECHO)).then_some(idle_gate::LEGACY_KEEPALIVE)
}

#[cfg(target_os = "windows")]
struct WindowsMediaHandle {
    codec: StreamCodecPreference,
    workers: native_pipeline::Workers<WindowsRawFrame>,
}

#[cfg(target_os = "windows")]
impl MediaHandle for WindowsMediaHandle {
    fn codec(&self) -> StreamCodecPreference {
        self.codec
    }
    fn idle_since(&self) -> Option<Instant> {
        self.workers.handoff.idle_since()
    }
    fn force_key_frame(&self) -> Result<(), SessionError> {
        self.workers
            .handoff
            .control(true, None)
            .then_some(())
            .ok_or(SessionError::MediaStopped)
    }

    fn update_bitrate(&self, bitrate: u32) -> Result<(), SessionError> {
        self.workers
            .handoff
            .control(false, Some(bitrate))
            .then_some(())
            .ok_or(SessionError::MediaStopped)
    }

    fn stop(&mut self) {
        self.workers.stop();
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct LinuxMediaSource {
    fps: u32,
    width: u32,
    height: u32,
    bitrate: u32,
    capture_audio: bool,
    output_name: Option<String>,
    codec: LinuxVideoCodec,
    scale_permille: u16,
}

#[cfg(any(target_os = "linux", test))]
fn downscale_bgra_nearest_into(
    src: &[u8],
    src_stride: usize,
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
    dst: &mut Vec<u8>,
    x_lut: &mut Vec<usize>,
) {
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 {
        dst.clear();
        return;
    }
    let (sw_u, sh_u, dw_u, dh_u) = (sw as usize, sh as usize, dw as usize, dh as usize);
    let dst_row_bytes = dw_u * 4;
    let total_bytes = dst_row_bytes * dh_u;
    if x_lut.len() != dw_u {
        x_lut.clear();
        x_lut.reserve(dw_u);
        for dx in 0..dw_u {
            x_lut.push(((dx as u64) * (sw as u64) / (dw as u64)) as usize);
        }
    }
    let full_src_ok = src_stride >= sw_u * 4
        && src_stride
            .checked_mul(sh_u.saturating_sub(1))
            .and_then(|base| base.checked_add(sw_u * 4))
            .is_some_and(|req| src.len() >= req);
    if full_src_ok {
        dst.clear();
        if dst.capacity() < total_bytes {
            dst.reserve_exact(total_bytes);
        }
        // SAFETY: Every byte in `0..total_bytes` is overwritten unconditionally below.
        unsafe {
            dst.set_len(total_bytes);
        }
        for dy in 0..dh_u {
            let sy = ((dy as u64) * (sh as u64) / (dh as u64)) as usize;
            let src_row = &src[sy * src_stride..sy * src_stride + sw_u * 4];
            let dst_row = &mut dst[dy * dst_row_bytes..(dy + 1) * dst_row_bytes];
            // SAFETY: align_to splits off any unaligned prefix/suffix; when both
            // slices are 4-byte aligned (normal for Vec<u8> and BGRA strides),
            // this copies one u32 per pixel with zero per-pixel u64 divisions.
            let (sp, src_u32, _) = unsafe { src_row.align_to::<u32>() };
            let (dp, dst_u32, _) = unsafe { dst_row.align_to_mut::<u32>() };
            if sp.is_empty() && dp.is_empty() && src_u32.len() == sw_u && dst_u32.len() == dw_u {
                for (dst_px, &sx) in dst_u32.iter_mut().zip(x_lut.iter()) {
                    *dst_px = src_u32[sx];
                }
            } else {
                for (dx, &sx) in x_lut.iter().enumerate() {
                    let s = sx * 4;
                    let d = dx * 4;
                    dst_row[d..d + 4].copy_from_slice(&src_row[s..s + 4]);
                }
            }
        }
    } else {
        dst.clear();
        dst.resize(total_bytes, 0);
        for dy in 0..dh_u {
            let sy = ((dy as u64) * (sh as u64) / (dh as u64)) as usize;
            let src_row_start = sy * src_stride;
            let dst_row_start = dy * dst_row_bytes;
            for (dx, &sx) in x_lut.iter().enumerate() {
                let src_px = src_row_start + sx * 4;
                let dst_px = dst_row_start + dx * 4;
                if src_px + 4 <= src.len() && dst_px + 4 <= dst.len() {
                    dst[dst_px..dst_px + 4].copy_from_slice(&src[src_px..src_px + 4]);
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn downscale_bgra_nearest(
    src: &[u8],
    src_stride: usize,
    sw: u32,
    sh: u32,
    dw: u32,
    dh: u32,
) -> Vec<u8> {
    if dw == 0 || dh == 0 || sw == 0 || sh == 0 {
        return Vec::new();
    }
    let total_bytes = (dw as usize) * (dh as usize) * 4;
    let mut dst = crate::buffer_pool::bgra_buffer_pool().checkout(total_bytes);
    thread_local! {
        static X_LUT_CACHE: std::cell::RefCell<(u32, u32, Vec<usize>)> =
            const { std::cell::RefCell::new((0, 0, Vec::new())) };
    }
    X_LUT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.0 != sw || cache.1 != dw {
            cache.0 = sw;
            cache.1 = dw;
            cache.2.clear();
        }
        downscale_bgra_nearest_into(src, src_stride, sw, sh, dw, dh, &mut dst, &mut cache.2);
    });
    dst
}

/// Pixels that go back to the buffer pool with their last user.
#[cfg(target_os = "linux")]
pub(crate) struct PooledBgra(pub(crate) Vec<u8>);

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(crate) struct LinuxRawFrame {
    pub(crate) bgra: Arc<PooledBgra>,
    pub(crate) stride: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) captured_at: Instant,
}

#[cfg(target_os = "linux")]
impl LinuxRawFrame {
    pub(crate) fn same_picture(&self, other: &Self) -> bool {
        (self.width, self.height, self.stride) == (other.width, other.height, other.stride)
            && self.bgra.0 == other.bgra.0
    }
}

#[cfg(target_os = "linux")]
impl Drop for PooledBgra {
    fn drop(&mut self) {
        let buf = std::mem::take(&mut self.0);
        crate::buffer_pool::bgra_buffer_pool().recycle(buf);
    }
}

#[cfg(target_os = "linux")]
struct LinuxSessionEncoder {
    encoder: LinuxVideoEncoder,
    times: native_pipeline::FrameTimes,
}

#[cfg(target_os = "linux")]
impl LinuxSessionEncoder {
    fn output(
        &mut self,
        frames: Vec<crate::encode_linux::EncodedFrame>,
    ) -> Result<Vec<VideoFrame>, String> {
        let encode_completed_at = Instant::now();
        frames
            .into_iter()
            .map(|encoded| {
                let (capture_at, encode_started_at) =
                    self.times.take(encoded.pts).ok_or_else(|| {
                        format!("encoder output has unknown input PTS {}", encoded.pts)
                    })?;
                Ok(VideoFrame {
                    data: encoded.data,
                    is_key_frame: encoded.is_key_frame,
                    capture_at,
                    encode_started_at,
                    encode_completed_at,
                })
            })
            .collect()
    }
}

#[cfg(target_os = "linux")]
impl native_pipeline::Encoder<LinuxRawFrame> for LinuxSessionEncoder {
    type Output = VideoFrame;
    type Error = String;

    fn force_keyframe(&mut self) {
        self.encoder.force_key_frame();
    }

    fn bitrate(&mut self, bitrate: u32) -> Result<Vec<VideoFrame>, String> {
        let frames = self
            .encoder
            .update_bitrate(bitrate as usize)
            .map_err(|error| format!("encoder bitrate: {error}"))?;
        self.output(frames)
    }

    fn encode(&mut self, frame: LinuxRawFrame) -> Result<Vec<VideoFrame>, String> {
        let mut frames = Vec::new();
        if (frame.width, frame.height) != self.encoder.dimensions() {
            // Capture resolution changed: adopt it instead of failing the
            // pipeline on every subsequent InvalidFrame.
            let drained = self
                .encoder
                .reconfigure(frame.width, frame.height)
                .map_err(|error| format!("encoder resize: {error}"))?;
            frames = self.output(drained)?;
        }
        // Record the input only after the encoder accepts it: a rejected
        // frame must not advance FrameTimes past the encoder's PTS counter,
        // and its pending entry must not leak.
        self.times.submitted(frame.captured_at, Instant::now());
        let encoded = self
            .encoder
            .encode_bgra(&frame.bgra.0, frame.stride)
            .map_err(|error| format!("encode: {error}"))?;
        frames.extend(self.output(encoded)?);
        Ok(frames)
    }
}

#[cfg(target_os = "linux")]
impl MediaSource for LinuxMediaSource {
    fn start_with_capabilities(
        &self,
        sender: SyncSender<MediaEvent>,
        peer: Capabilities,
    ) -> Result<Box<dyn MediaHandle>, SessionError> {
        let metadata_cursor = peer.contains(Capabilities::CURSOR_METADATA);
        let (codec_tx, codec_rx) = mpsc::sync_channel(1);
        let mut workers = native_pipeline::Workers::<LinuxRawFrame>::new();
        {
            let sender = sender.clone();
            let fps = self.fps.max(1);
            let scale_permille = self.scale_permille;
            let effective = reprobe_output_name(self.output_name.as_deref());
            let output_name = effective;
            workers.spawn("maho-linux-capture", true, move |handoff| {
                if let Err(error) = linux_capture_pipeline::run(
                    &handoff,
                    &sender,
                    output_name,
                    fps,
                    scale_permille,
                    metadata_cursor,
                ) {
                    if !handoff.is_stopped() {
                        native_media_error(&handoff, &sender, error);
                    }
                }
            })?;
        }
        {
            let sender = sender.clone();
            let config = LinuxEncoderConfig {
                width: self.width,
                height: self.height,
                bitrate: self.bitrate as usize,
                fps: self.fps.max(1),
                keyframe_interval: 0,
                preferred_codec: self.codec,
            };
            workers.spawn("maho-linux-encode", true, move |handoff| {
                let result = native_pipeline::run_encoder(
                    &handoff,
                    || {
                        LinuxVideoEncoder::new(config)
                            .map(|encoder| {
                                let _ = codec_tx.send(match encoder.codec() {
                                    LinuxVideoCodec::Hevc => StreamCodecPreference::Hevc,
                                    LinuxVideoCodec::H264 => StreamCodecPreference::H264,
                                    LinuxVideoCodec::Mjpeg => StreamCodecPreference::Auto,
                                });
                                LinuxSessionEncoder {
                                    encoder,
                                    times: native_pipeline::FrameTimes::new(),
                                }
                            })
                            .map_err(|error| format!("encoder init: {error}"))
                    },
                    |frame| emit_linux_video(&handoff, &sender, frame),
                );
                if let Err(error) = result {
                    native_media_error(&handoff, &sender, error);
                }
            })?;
        }
        if self.capture_audio {
            workers.spawn("maho-linux-audio", false, move |handoff| {
                run_linux_audio(handoff, sender);
            })?;
        }
        workers.handoff.activate();
        let codec = codec_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| SessionError::MediaStopped)?;
        Ok(Box::new(LinuxMediaHandle { workers, codec }))
    }
}

#[cfg(target_os = "linux")]
fn emit_linux_video<T>(
    handoff: &native_pipeline::Handoff<T>,
    sender: &SyncSender<MediaEvent>,
    frame: VideoFrame,
) -> bool {
    let keyframe = frame.is_key_frame;
    let sent = sender.send(MediaEvent::Video(frame)).is_ok();
    if sent && keyframe {
        handoff.mark_keyframe_emitted();
    }
    sent
}

#[cfg(target_os = "linux")]
fn run_linux_audio<T>(handoff: Arc<native_pipeline::Handoff<T>>, sender: SyncSender<MediaEvent>) {
    use crate::audio_linux::LinuxAudioCapture;
    let mut retry = Duration::from_millis(250);
    while !handoff.is_stopped() {
        let mut capture = match LinuxAudioCapture::open_cancellable(handoff.cancellation()) {
            Ok(capture) => capture,
            Err(error) => {
                warn!(%error, "Audio capture unavailable");
                handoff.report_audio_unavailable(error.to_string());
                handoff.pace_until(Instant::now() + retry);
                retry = (retry * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        let slot = Arc::new(native_pipeline::LatestAudio::default());
        let mut samples = [0.0_f32; 1920];
        while !handoff.is_stopped() {
            match capture.read_interleaved_f32_cancellable(
                &mut samples,
                handoff.cancellation(),
                Duration::from_millis(50),
            ) {
                Ok(0) => {}
                Ok(count) => {
                    retry = Duration::from_millis(250);
                    let captured_at = Instant::now();
                    let mut pcm = Vec::with_capacity(count * 4);
                    for sample in &samples[..count] {
                        pcm.extend_from_slice(&sample.to_le_bytes());
                    }
                    if slot.publish(native_pipeline::AudioBlock { pcm, captured_at }) {
                        match sender.try_send(MediaEvent::NativeAudio(Arc::clone(&slot))) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => slot.notification_rejected(),
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                handoff.stop();
                                break;
                            }
                        }
                    }
                }
                Err(error) => {
                    if !handoff.is_stopped() {
                        warn!(%error, "Audio capture ended");
                        handoff.report_audio_unavailable(error.to_string());
                    }
                    break;
                }
            }
        }

        // Drop/reap before retry so no failed recorder survives the reopen.
        drop(capture);
        handoff.pace_until(Instant::now() + retry);
        retry = (retry * 2).min(Duration::from_secs(5));
    }
}

#[cfg(target_os = "linux")]
struct LinuxMediaHandle {
    codec: StreamCodecPreference,
    workers: native_pipeline::Workers<LinuxRawFrame>,
}

#[cfg(target_os = "linux")]
impl MediaHandle for LinuxMediaHandle {
    fn take_audio_error(&self) -> Option<String> {
        self.workers.handoff.take_audio_error()
    }
    fn codec(&self) -> StreamCodecPreference {
        self.codec
    }
    fn idle_since(&self) -> Option<Instant> {
        self.workers.handoff.idle_since()
    }
    fn force_key_frame(&self) -> Result<(), SessionError> {
        self.workers
            .handoff
            .control(true, None)
            .then_some(())
            .ok_or(SessionError::MediaStopped)
    }

    fn update_bitrate(&self, bitrate: u32) -> Result<(), SessionError> {
        self.workers
            .handoff
            .control(false, Some(bitrate))
            .then_some(())
            .ok_or(SessionError::MediaStopped)
    }

    fn stop(&mut self) {
        self.workers.stop();
    }
}

/// Converts a 2x2-aligned rectangle `[x0..x1) x [y0..y1)` of BGRA8 pixels into
/// full-range BT.601 NV12 in-place, reading each 2x2 block once and computing
/// 2x2-averaged chroma once per row pair.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
fn bgra_to_nv12_rect_into(
    w: usize,
    h: usize,
    bgra: &[u8],
    stride: usize,
    nv12: &mut [u8],
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) {
    let y_len = w * h;
    let (y_plane, uv_plane) = nv12.split_at_mut(y_len);
    for row in (y0..y1).step_by(2) {
        let src0 = &bgra[row * stride..row * stride + w * 4];
        let src1 = &bgra[(row + 1) * stride..(row + 1) * stride + w * 4];
        let (y_row0, y_row1) = y_plane[row * w..(row + 2) * w].split_at_mut(w);
        let uv_row = &mut uv_plane[(row / 2) * w..(row / 2 + 1) * w];
        for col in (x0..x1).step_by(2) {
            let p0 = col * 4;
            let b00 = i32::from(src0[p0]);
            let g00 = i32::from(src0[p0 + 1]);
            let r00 = i32::from(src0[p0 + 2]);
            let b01 = i32::from(src0[p0 + 4]);
            let g01 = i32::from(src0[p0 + 5]);
            let r01 = i32::from(src0[p0 + 6]);

            let b10 = i32::from(src1[p0]);
            let g10 = i32::from(src1[p0 + 1]);
            let r10 = i32::from(src1[p0 + 2]);
            let b11 = i32::from(src1[p0 + 4]);
            let g11 = i32::from(src1[p0 + 5]);
            let r11 = i32::from(src1[p0 + 6]);

            y_row0[col] = ((77 * r00 + 150 * g00 + 29 * b00 + 128) >> 8).clamp(0, 255) as u8;
            y_row0[col + 1] = ((77 * r01 + 150 * g01 + 29 * b01 + 128) >> 8).clamp(0, 255) as u8;
            y_row1[col] = ((77 * r10 + 150 * g10 + 29 * b10 + 128) >> 8).clamp(0, 255) as u8;
            y_row1[col + 1] = ((77 * r11 + 150 * g11 + 29 * b11 + 128) >> 8).clamp(0, 255) as u8;

            let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            uv_row[col] =
                (128 + ((-43 * r_avg - 85 * g_avg + 128 * b_avg + 128) >> 8)).clamp(0, 255) as u8;
            uv_row[col + 1] =
                (128 + ((128 * r_avg - 107 * g_avg - 21 * b_avg + 128) >> 8)).clamp(0, 255) as u8;
        }
    }
}

/// Full-frame BGRA8 -> NV12 conversion into a reusable caller-owned buffer.
/// Processes rows in 2x2 pairs so chroma is averaged and written once per pair.
#[cfg(any(target_os = "windows", test))]
fn bgra_to_nv12_into(
    width: u32,
    height: u32,
    bgra: &[u8],
    stride: usize,
    nv12: &mut Vec<u8>,
) -> Result<(), &'static str> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err("display dimensions must be non-zero and even");
    }
    let row_bytes = w.checked_mul(4).ok_or("display dimensions overflow")?;
    let min_bgra = stride.checked_mul(h).ok_or("bgra buffer size overflow")?;
    if stride < row_bytes || bgra.len() < min_bgra {
        return Err("bgra buffer smaller than stride * height");
    }
    let y_len = w.checked_mul(h).ok_or("display dimensions overflow")?;
    let needed = y_len
        .checked_add(y_len / 2)
        .ok_or("display dimensions overflow")?;
    if nv12.len() != needed {
        nv12.clear();
        if nv12.capacity() < needed {
            nv12.reserve_exact(needed);
        }
        // SAFETY: `bgra_to_nv12_rect_into(0..w, 0..h)` writes every byte of
        // both the Y plane (`w * h`) and UV plane (`w * h / 2`).
        unsafe {
            nv12.set_len(needed);
        }
    }
    bgra_to_nv12_rect_into(w, h, bgra, stride, nv12, 0, 0, w, h);
    Ok(())
}

/// Incrementally updates only the 2x2-aligned DXGI dirty rectangles inside a
/// persistent NV12 buffer when dimensions are unchanged, no move rects are
/// present, and total dirty area is at most 50% of the frame. Falls back to
/// full-frame conversion otherwise. Returns `Ok(true)` if the dirty-rect fast
/// path was used, `Ok(false)` if a full-frame conversion ran.
#[cfg(any(target_os = "windows", test))]
#[allow(clippy::too_many_arguments)]
fn bgra_to_nv12_dirty_rects(
    width: u32,
    height: u32,
    bgra: &[u8],
    stride: usize,
    nv12: &mut Vec<u8>,
    dirty_rects: &[(u32, u32, u32, u32)],
    has_moves: bool,
    same_dims: bool,
) -> Result<bool, &'static str> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err("display dimensions must be non-zero and even");
    }
    let row_bytes = w.checked_mul(4).ok_or("display dimensions overflow")?;
    let min_bgra = stride.checked_mul(h).ok_or("bgra buffer size overflow")?;
    if stride < row_bytes || bgra.len() < min_bgra {
        return Err("bgra buffer smaller than stride * height");
    }
    let y_len = w.checked_mul(h).ok_or("display dimensions overflow")?;
    let needed = y_len
        .checked_add(y_len / 2)
        .ok_or("display dimensions overflow")?;
    if same_dims && !has_moves && !dirty_rects.is_empty() && nv12.len() == needed {
        let frame_area = (w as u64) * (h as u64);
        let mut dirty_area = 0_u64;
        for &(rx, ry, rw, rh) in dirty_rects {
            if rw == 0 || rh == 0 {
                continue;
            }
            let x0 = (rx as usize).min(w) & !1;
            let y0 = (ry as usize).min(h) & !1;
            let x1 = (((rx as usize).saturating_add(rw as usize).min(w) + 1) & !1).min(w);
            let y1 = (((ry as usize).saturating_add(rh as usize).min(h) + 1) & !1).min(h);
            if x1 > x0 && y1 > y0 {
                dirty_area = dirty_area.saturating_add(((x1 - x0) as u64) * ((y1 - y0) as u64));
            }
        }
        if dirty_area > 0 && dirty_area.saturating_mul(2) <= frame_area {
            for &(rx, ry, rw, rh) in dirty_rects {
                if rw == 0 || rh == 0 {
                    continue;
                }
                let x0 = (rx as usize).min(w) & !1;
                let y0 = (ry as usize).min(h) & !1;
                let x1 = (((rx as usize).saturating_add(rw as usize).min(w) + 1) & !1).min(w);
                let y1 = (((ry as usize).saturating_add(rh as usize).min(h) + 1) & !1).min(h);
                if x1 > x0 && y1 > y0 {
                    bgra_to_nv12_rect_into(w, h, bgra, stride, nv12, x0, y0, x1, y1);
                }
            }
            return Ok(true);
        }
    }
    bgra_to_nv12_into(width, height, bgra, stride, nv12)?;
    Ok(false)
}

/// Whether an acquired DXGI update shows the same picture as before. `last_present_time` is 0
/// when nothing was presented, e.g. only the pointer moved. Empty dirty and move lists prove
/// nothing: dxgi-capture-rs also returns them when it could not read the lists.
#[cfg(any(target_os = "windows", test))]
fn dxgi_unchanged(resync: bool, last_present_time: i64) -> bool {
    !resync && last_present_time == 0
}

/// Persistent `Arc<Vec<u8>>` BGRA8 -> NV12 conversion with dirty-rect reuse.
/// Without dirty rects the whole frame is converted.
/// Mutates the backing buffer in place via `Arc::make_mut` with zero copy or
/// allocation whenever the encoder has released the previous frame, or
/// copy-on-writes cleanly when an older `Arc` is still held.
#[cfg(any(target_os = "windows", test))]
fn bgra_to_nv12_persistent(
    width: u32,
    height: u32,
    bgra: &[u8],
    stride: usize,
    dirty_rects: &[(u32, u32, u32, u32)],
    persistent: &mut Option<(u32, u32, Arc<Vec<u8>>)>,
) -> Result<Arc<Vec<u8>>, &'static str> {
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err("display dimensions must be non-zero and even");
    }
    let row_bytes = w.checked_mul(4).ok_or("display dimensions overflow")?;
    let min_bgra = stride.checked_mul(h).ok_or("bgra buffer size overflow")?;
    if stride < row_bytes || bgra.len() < min_bgra {
        return Err("bgra buffer smaller than stride * height");
    }
    let y_len = w.checked_mul(h).ok_or("display dimensions overflow")?;
    let total_len = y_len
        .checked_add(y_len / 2)
        .ok_or("display dimensions overflow")?;

    let reuse_prev = persistent
        .as_ref()
        .is_some_and(|(pw, ph, buf)| *pw == width && *ph == height && buf.len() == total_len);
    if !reuse_prev {
        *persistent = Some((width, height, Arc::new(Vec::new())));
    }
    let (_, _, arc_buf) = persistent.as_mut().expect("initialized above");
    let nv12 = Arc::make_mut(arc_buf);
    bgra_to_nv12_dirty_rects(
        width,
        height,
        bgra,
        stride,
        nv12,
        dirty_rects,
        false,
        reuse_prev,
    )?;
    Ok(Arc::clone(arc_buf))
}

/// Requested pipeline configuration passed to the restart factory. Only the
/// Linux CPU source reads every field (the test factory ignores them), and
/// other platforms reject restarts.
#[cfg_attr(any(not(target_os = "linux"), test), allow(dead_code))]
struct StreamRestart {
    width: u32,
    height: u32,
    scale_permille: u16,
    fps: u32,
    codec: StreamCodecPreference,
    output_name: Option<String>,
    bitrate: u32,
}

#[path = "direct_path.rs"]
mod direct_path;
#[cfg(test)]
#[path = "mic_session_tests.rs"]
mod mic_session_tests;
#[path = "transport_recovery.rs"]
mod transport_recovery;
#[cfg(test)]
#[path = "transport_recovery_tests.rs"]
mod transport_recovery_tests;
#[path = "udp_input.rs"]
mod udp_input;
#[path = "udp_recovery.rs"]
mod udp_recovery;

type RestartFactory = Arc<dyn Fn(&StreamRestart) -> Arc<dyn MediaSource> + Send + Sync>;

pub struct HostServer {
    guests: Arc<GuestRegistry>,
    config: HostConfig,
    tcp_listener: TcpListener,
    udp_socket: UdpSocket,
    /// Sole owner of shared-socket reads: registered peers' inboxes plus the
    /// admission inbox for unknown endpoints.
    udp_recovery: Arc<Mutex<udp_recovery::UdpRecoveryRoutes>>,
    media_source: Arc<dyn MediaSource>,
    restart_factory: Option<RestartFactory>,
    /// Present only for a server built by [`HostServer::bind_synthetic_for_test`]:
    /// received input is recorded here instead of reaching a platform injector.
    #[cfg(feature = "testing")]
    synthetic: Option<Arc<SyntheticHostObserver>>,
    /// Capabilities a test keeps this host from advertising.
    #[cfg(feature = "testing")]
    withheld_capabilities: Capabilities,
    #[cfg(test)]
    synthetic_starts: Option<Arc<std::sync::atomic::AtomicUsize>>,
    lockout: Arc<Mutex<BootstrapLockout>>,
    pairing_deadline: Option<Instant>,
    bootstrap_identity: Option<PskIdentity>,
    preauth_timeout: Duration,
    pub session_stall_timeout: Duration,
    _advertisement: Option<ferryx_rd_net::discovery::ServiceAdvertiser>,
    #[cfg(all(test, target_os = "linux"))]
    prepared_admission_input: Mutex<Option<LinuxInputInjector>>,
    #[cfg(all(target_os = "linux", test))]
    refuse_input_injection: std::sync::atomic::AtomicBool,
    display_modes: Arc<DisplayModeRegistry>,
    mic_hub: Arc<MicMixerHub>,
    /// Keeps a headless host's own X server for as long as this host or a session of it runs.
    #[cfg(target_os = "linux")]
    _display_lease: crate::capture_linux_x11::DisplayLease,
}

#[cfg(test)]
thread_local! {
    static BOOTSTRAP_DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn derive_bootstrap_identity(pin: &str) -> Result<PskIdentity, TlsPskError> {
    #[cfg(test)]
    BOOTSTRAP_DERIVATIONS.with(|count| count.set(count.get() + 1));
    PskIdentity::bootstrap(pin)
}

fn host_guest_capabilities() -> Capabilities {
    let mut capabilities = Capabilities::HOST_STATUS
        | Capabilities::SESSION_ENDED
        | Capabilities::GUEST_PERMISSIONS
        | Capabilities::PAIRING_TRUST
        | Capabilities::RTT_PROBE
        | Capabilities::UDP_INPUT
        | Capabilities::FEC_NACK
        | Capabilities::AUDIO_SOURCE_TIME
        | Capabilities::AUDIO_OPUS
        | Capabilities::CLOCK_CORRELATION
        | Capabilities::DIRECT_PATH
        | Capabilities::DIRECT_PATH_ECHO
        | Capabilities::INPUT_ECHO
        | Capabilities::UNICODE_TEXT
        | Capabilities::WHEEL_UNIT
        | Capabilities::INPUT_STATUS
        | Capabilities::CONTROL_OWNERSHIP
        | Capabilities::current_host_os();
    #[cfg(target_os = "windows")]
    {
        capabilities |= Capabilities::SECURE_ATTENTION;
        if crate::gamepad_windows::available() {
            capabilities |= Capabilities::GAMEPAD;
        }
    }
    #[cfg(target_os = "linux")]
    {
        capabilities |= Capabilities::CURSOR_METADATA | Capabilities::CURSOR_SHAPE;
    }
    #[cfg(target_os = "linux")]
    if crate::gamepad_linux::available() {
        capabilities |= Capabilities::GAMEPAD;
    }
    if cfg!(any(
        target_os = "windows",
        target_os = "linux",
        target_os = "macos"
    )) {
        capabilities |= Capabilities::TEXT_CLIPBOARD_SYNC
            | Capabilities::CLIPBOARD_TEXT_CHUNK
            | Capabilities::DISPLAY_MODE;
    }
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        capabilities |= Capabilities::CLIPBOARD_IMAGE | Capabilities::CURSOR_SHAPE;
    }
    #[cfg(target_os = "linux")]
    if crate::clipboard_linux::ClipboardBackend::detect().is_ok() {
        capabilities |= Capabilities::CLIPBOARD_IMAGE;
    }
    if mic_uplink_advertised() {
        capabilities |= Capabilities::MIC_UPLINK;
    }
    capabilities
}

/// What the host offers one session. A share gets no direct path, which would leave the relay and
/// show the viewer this host's addresses.
fn offered_capabilities(share: bool) -> Capabilities {
    let capabilities = host_guest_capabilities();
    if !share {
        return capabilities;
    }
    let direct = Capabilities::DIRECT_PATH | Capabilities::DIRECT_PATH_ECHO;
    Capabilities::from_bits_retain(capabilities.bits() & !direct.bits())
}

/// Whether this host advertises `Capabilities::MIC_UPLINK`: every host can
/// receive `MicFrame`s; `MicStatus` tells the guest whether its virtual
/// microphone is installed.
pub fn mic_uplink_advertised() -> bool {
    true
}

/// How often an active guest gets `MicStats`.
const MIC_STATS_INTERVAL: Duration = Duration::from_secs(1);

fn send_session_end(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    peer: Capabilities,
    reason: SessionEndReason,
) -> Result<(), SessionError> {
    send_tcp_control(
        stream,
        if peer.contains(Capabilities::SESSION_ENDED) {
            ControlMessage::SessionEnded(SessionEnded { reason })
        } else {
            ControlMessage::Disconnect
        },
    )
}

/// How long a guest that gets control waits for the others to release what they hold.
const CONTROL_HANDOVER_TIMEOUT: Duration = Duration::from_millis(250);

/// The permissions a guest is told. One that understands control ownership keeps seeing its own
/// grant, so that it can offer to take control; an older one just becomes view-only.
fn announced_permissions(
    peer: Capabilities,
    granted: GuestPermissions,
    effective: GuestPermissions,
) -> GuestPermissions {
    if peer.contains(Capabilities::CONTROL_OWNERSHIP) {
        granted
    } else {
        effective
    }
}

fn send_permissions(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    peer: Capabilities,
    permissions: GuestPermissions,
) -> Result<(), SessionError> {
    if peer.contains(Capabilities::GUEST_PERMISSIONS) {
        send_tcp_control(stream, ControlMessage::GuestPermissions(permissions))?;
    } else if peer.contains(Capabilities::STREAM_OPTIONS) {
        send_tcp_control(
            stream,
            ControlMessage::HostPolicy(HostPolicy {
                allow_input: permissions.keyboard && permissions.mouse,
                allow_clipboard: permissions.clipboard,
            }),
        )?;
    }
    Ok(())
}

impl HostServer {
    pub fn guest_registry(&self) -> Arc<GuestRegistry> {
        self.guests.clone()
    }

    pub fn set_secure_attention_handler(
        &self,
        handler: Arc<dyn crate::guests::SecureAttentionHandler>,
    ) {
        self.guests.set_secure_attention_handler(handler);
    }

    pub fn sessions(&self) -> Vec<GuestSession> {
        self.guests.sessions()
    }

    /// The virtual-microphone mixer every session of this host feeds.
    pub fn mic_hub(&self) -> &Arc<MicMixerHub> {
        &self.mic_hub
    }

    /// Makes every session of this host feed `hub` instead of its own. A
    /// host that is restarted keeps one hub, so its guests, sink state and
    /// change listener survive the restart. Call before serving.
    pub fn set_mic_hub(&mut self, hub: Arc<MicMixerHub>) {
        self.mic_hub = hub;
    }

    pub fn kick_session(&self, id: &str) -> bool {
        self.guests.kick(id)
    }

    pub fn kick_all_sessions(&self) -> usize {
        self.guests.kick_all()
    }

    pub fn subscribe_events(&self) -> Receiver<crate::guests::HostEvent> {
        self.guests.subscribe()
    }

    pub fn pending_requests(&self) -> Vec<PendingRequest> {
        self.guests.pending_requests()
    }

    pub fn approve_request(&self, id: &str, trust: PairingTrust) -> bool {
        self.guests.respond(id, Some(trust))
    }

    pub fn deny_request(&self, id: &str) -> bool {
        self.guests.respond(id, None)
    }

    pub fn set_guest_permissions(
        &self,
        pairing_id: &str,
        permissions: GuestPermissions,
    ) -> Result<(), SessionError> {
        self.guests.set_guest_permissions(pairing_id, permissions)
    }

    /// Topology for `HostDisplayList` and for the stream-option geometry math.
    ///
    /// A synthetic test host reports exactly one display, sized by its spec, so
    /// a restart request resolves the same dimensions on every machine instead
    /// of inheriting the display the test happens to run on.
    fn displays(&self) -> Vec<HostDisplay> {
        #[cfg(feature = "testing")]
        if self.synthetic.is_some() {
            let name = if self.config.host_name.is_empty() {
                "primary"
            } else {
                &self.config.host_name
            };
            return vec![HostDisplay {
                index: 0,
                width: self.config.display.pixel_width,
                height: self.config.display.pixel_height,
                primary: true,
                name: truncate_str_to_bytes(name, MAX_HOST_DISPLAY_NAME_BYTES).to_owned(),
            }];
        }
        host_displays(&self.config)
    }

    /// [`Self::displays`] as a closure the per-connection probe worker can own.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn display_probe(&self) -> impl Fn() -> Vec<HostDisplay> + Send + 'static {
        #[cfg(feature = "testing")]
        let synthetic = self.synthetic.is_some().then(|| self.displays());
        let config = self.config.clone();
        move || {
            #[cfg(feature = "testing")]
            if let Some(displays) = &synthetic {
                return displays.clone();
            }
            host_displays(&config)
        }
    }

    fn permission_ceiling(&self, host_caps: Capabilities, clipboard: bool) -> GuestPermissions {
        let policy = self.config.host_policy();
        GuestPermissions {
            keyboard: policy.allow_input,
            mouse: policy.allow_input,
            gamepad: policy.allow_input && host_caps.contains(Capabilities::GAMEPAD),
            clipboard: policy.allow_clipboard
                && clipboard
                && cfg!(any(
                    target_os = "linux",
                    target_os = "windows",
                    target_os = "macos"
                )),
            audio: self.config.capture_audio,
        }
    }

    pub fn bind(mut config: HostConfig) -> Result<Self, SessionError> {
        let fps = if config.frames_per_second == 0 {
            60
        } else {
            config.frames_per_second
        };
        config.bitrate = starting_bitrate(
            config.display.pixel_width,
            config.display.pixel_height,
            fps,
            StreamCodecPreference::Auto,
            config.bitrate,
        );
        let media_source = Self::default_media_source(&config, fps)?;
        Self::bind_with_media_advertising(config, media_source, true)
    }

    /// Same as [`HostServer::bind`] but never starts LAN discovery advertising. Embedders that
    /// publish reachability themselves (Ferryx paired hosts) use this.
    pub fn bind_unadvertised(mut config: HostConfig) -> Result<Self, SessionError> {
        let fps = if config.frames_per_second == 0 {
            60
        } else {
            config.frames_per_second
        };
        config.bitrate = starting_bitrate(
            config.display.pixel_width,
            config.display.pixel_height,
            fps,
            StreamCodecPreference::Auto,
            config.bitrate,
        );
        let media_source = Self::default_media_source(&config, fps)?;
        Self::bind_with_media_advertising(config, media_source, false)
    }

    /// Binds a real host (TLS-PSK, encrypted UDP, stream options, audio, input)
    /// whose media comes from `spec` instead of a display.
    ///
    /// Dev-only seam for embedder integration tests: `src-tauri` drives the
    /// loopback contract without Screen Recording permission, uinput access or a
    /// physical display. The restart factory answers `StreamOptionsRequest` with
    /// a fresh synthetic source, so `StreamOptionsActive` follows the same code
    /// path a real capture pipeline takes.
    #[cfg(feature = "testing")]
    pub fn bind_synthetic_for_test(
        mut config: HostConfig,
        spec: SyntheticHostSpec,
    ) -> Result<(Self, Arc<SyntheticHostObserver>), SessionError> {
        // The synthetic stream is the only display this host has, so the
        // handshake geometry, `HostDisplayList` and the restart math all derive
        // from the spec rather than from an absent capture device.
        config.display = DisplayInfo {
            desktop_x: 0,
            desktop_y: 0,
            logical_width: spec.width.max(1),
            logical_height: spec.height.max(1),
            pixel_width: spec.width.max(1),
            pixel_height: spec.height.max(1),
            scale_factor_milli: 1_000,
        };
        let observer = Arc::new(SyntheticHostObserver {
            refuses_input: spec.refuses_input,
            ..SyntheticHostObserver::default()
        });
        let capture_audio = config.capture_audio;
        let source: Arc<dyn MediaSource> = Arc::new(SyntheticHostSource::new(
            &spec,
            spec.codec,
            spec.frame_interval,
            capture_audio,
        ));
        let factory_observer = Arc::clone(&observer);
        let factory: RestartFactory = Arc::new(move |restart: &StreamRestart| {
            factory_observer.record_restart(restart.fps, restart.scale_permille, restart.codec);
            Arc::new(SyntheticHostSource::new(
                &spec,
                restart.codec,
                spec.frame_interval,
                capture_audio,
            )) as Arc<dyn MediaSource>
        });
        let mut server =
            Self::bind_with_media_advertising_and_factory(config, source, Some(factory), false)?;
        server.synthetic = Some(Arc::clone(&observer));
        // A synthetic host has no physical display to switch.
        server.display_modes = Arc::new(DisplayModeRegistry::open(
            Arc::new(UnsupportedBackend),
            server
                .config
                .pairing_store
                .path()
                .with_file_name(DISPLAY_MODE_RESTORE_FILE),
        ));
        Ok((server, observer))
    }

    /// Keeps this host from advertising `capabilities`, standing in for a build without them.
    #[cfg(feature = "testing")]
    pub fn withhold_capabilities_for_test(&mut self, capabilities: Capabilities) {
        self.withheld_capabilities = capabilities;
    }

    #[cfg(all(target_os = "macos", not(test)))]
    fn probe_initial_mac_display(&self) -> DisplayInfo {
        #[cfg(feature = "testing")]
        if self.synthetic.is_some() {
            return self.config.display;
        }
        resolve_initial_mac_display(
            self.config.output_name.as_deref(),
            self.config.display,
            |id| ScreenCapture::display_info_for(id).ok(),
            || ScreenCapture::display_info().ok(),
        )
    }

    #[cfg(target_os = "macos")]
    fn default_media_source(
        config: &HostConfig,
        fps: u32,
    ) -> Result<Arc<dyn MediaSource>, SessionError> {
        Ok(Arc::new(MacMediaSource {
            config: CaptureConfig {
                display_id: None,
                width: config.display.pixel_width,
                height: config.display.pixel_height,
                frames_per_second: fps,
                capture_audio: config.capture_audio,
            },
            codec: VtCodec::Hevc,
            encoder: EncoderConfig {
                width: config.display.pixel_width,
                height: config.display.pixel_height,
                frames_per_second: fps,
                bitrate: config.bitrate,
                key_frame_interval: fps.saturating_mul(10),
            },
        }))
    }

    #[cfg(target_os = "linux")]
    fn default_media_source(
        config: &HostConfig,
        fps: u32,
    ) -> Result<Arc<dyn MediaSource>, SessionError> {
        let cpu = LinuxMediaSource {
            fps,
            width: config.display.pixel_width,
            height: config.display.pixel_height,
            bitrate: config.bitrate,
            capture_audio: config.capture_audio,
            output_name: config.output_name.clone(),
            codec: LinuxVideoCodec::Hevc,
            scale_permille: 1000,
        };
        Ok(select_linux_source(cpu))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    fn default_media_source(
        _config: &HostConfig,
        _fps: u32,
    ) -> Result<Arc<dyn MediaSource>, SessionError> {
        Err(SessionError::Store(
            "no media source is wired for this platform yet".into(),
        ))
    }

    #[cfg(target_os = "windows")]
    fn default_media_source(
        config: &HostConfig,
        fps: u32,
    ) -> Result<Arc<dyn MediaSource>, SessionError> {
        let cpu = WindowsMediaSource {
            display_index: 0,
            fps,
            width: config.display.pixel_width,
            height: config.display.pixel_height,
            bitrate: config.bitrate,
            codec: VideoCodec::H264,
            capture_audio: config.capture_audio,
            desktop_x: config.display.desktop_x,
            desktop_y: config.display.desktop_y,
        };
        Ok(select_windows_source(
            cpu,
            None,
            StreamCodecPreference::Auto,
        ))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    fn default_media_source(
        _config: &HostConfig,
        _fps: u32,
    ) -> Result<Arc<dyn MediaSource>, SessionError> {
        Err(SessionError::Store(
            "no media source is wired for this platform yet".into(),
        ))
    }

    #[cfg(test)]
    fn bind_synthetic(config: HostConfig, frame_count: u32) -> Result<Self, SessionError> {
        let restart_starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let synthetic = Arc::new(SyntheticMediaSource {
            frame_count,
            restart_starts: Arc::clone(&restart_starts),
        });
        let factory_source = Arc::clone(&synthetic);
        let factory: RestartFactory =
            Arc::new(move |_restart| Arc::clone(&factory_source) as Arc<dyn MediaSource>);
        let mut server =
            Self::bind_with_media_advertising_and_factory(config, synthetic, Some(factory), false)?;
        server.synthetic_starts = Some(restart_starts);
        Ok(server)
    }

    #[cfg(test)]
    fn bind_with_media(
        config: HostConfig,
        media_source: Arc<dyn MediaSource>,
    ) -> Result<Self, SessionError> {
        Self::bind_with_media_advertising_and_factory(config, media_source, None, false)
    }

    fn bind_with_media_advertising(
        config: HostConfig,
        media_source: Arc<dyn MediaSource>,
        advertise: bool,
    ) -> Result<Self, SessionError> {
        #[cfg(all(target_os = "linux", not(test)))]
        let factory: Option<RestartFactory> = {
            let config_clone = config.clone();
            Some(Arc::new(move |restart: &StreamRestart| {
                let preferred_codec = match restart.codec {
                    StreamCodecPreference::H264 => LinuxVideoCodec::H264,
                    StreamCodecPreference::Hevc | StreamCodecPreference::Auto => {
                        LinuxVideoCodec::Hevc
                    }
                };
                select_linux_source(LinuxMediaSource {
                    fps: restart.fps,
                    width: restart.width,
                    height: restart.height,
                    bitrate: restart.bitrate,
                    capture_audio: config_clone.capture_audio,
                    output_name: restart.output_name.clone(),
                    codec: preferred_codec,
                    scale_permille: restart.scale_permille,
                })
            }))
        };
        #[cfg(all(target_os = "macos", not(test)))]
        let factory: Option<RestartFactory> = {
            let config = config.clone();
            Some(Arc::new(move |restart: &StreamRestart| {
                Arc::new(MacMediaSource {
                    config: CaptureConfig {
                        display_id: restart
                            .output_name
                            .as_deref()
                            .and_then(|id| id.parse().ok()),
                        width: restart.width,
                        height: restart.height,
                        frames_per_second: restart.fps,
                        capture_audio: config.capture_audio,
                    },
                    codec: if restart.codec == StreamCodecPreference::H264 {
                        VtCodec::H264
                    } else {
                        VtCodec::Hevc
                    },
                    encoder: EncoderConfig {
                        width: restart.width,
                        height: restart.height,
                        frames_per_second: restart.fps,
                        bitrate: restart.bitrate,
                        key_frame_interval: restart.fps.saturating_mul(10),
                    },
                })
            }))
        };
        #[cfg(all(target_os = "windows", not(test)))]
        let factory: Option<RestartFactory> = {
            let config = config.clone();
            Some(Arc::new(move |restart: &StreamRestart| {
                let display_index = crate::capture_windows::enumerate_displays()
                    .ok()
                    .and_then(|list| {
                        list.iter().position(|display| {
                            Some(display.name.as_str()) == restart.output_name.as_deref()
                        })
                    })
                    .unwrap_or(0);
                let meta = WindowsCapture::selected_output_metadata(display_index).ok();
                let target =
                    (restart.scale_permille != 1000).then_some((restart.width, restart.height));
                select_windows_source(
                    WindowsMediaSource {
                        display_index,
                        fps: restart.fps,
                        width: meta.as_ref().map_or(restart.width, |m| m.pixel_width),
                        height: meta.as_ref().map_or(restart.height, |m| m.pixel_height),
                        bitrate: restart.bitrate,
                        codec: if restart.codec == StreamCodecPreference::Hevc {
                            VideoCodec::Hevc
                        } else {
                            VideoCodec::H264
                        },
                        capture_audio: config.capture_audio,
                        desktop_x: meta.as_ref().map_or(0, |m| m.desktop_x),
                        desktop_y: meta.as_ref().map_or(0, |m| m.desktop_y),
                    },
                    target,
                    restart.codec,
                )
            }))
        };
        #[cfg(not(any(
            all(target_os = "linux", not(test)),
            all(target_os = "macos", not(test)),
            all(target_os = "windows", not(test))
        )))]
        let factory: Option<RestartFactory> = None;

        Self::bind_with_media_advertising_and_factory(config, media_source, factory, advertise)
    }

    fn bind_with_media_advertising_and_factory(
        config: HostConfig,
        media_source: Arc<dyn MediaSource>,
        restart_factory: Option<RestartFactory>,
        advertise: bool,
    ) -> Result<Self, SessionError> {
        if config
            .bootstrap_pin
            .as_ref()
            .is_some_and(|pin| pin.len() != 8 || !pin.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(SessionError::InvalidPin);
        }
        let tcp_listener = TcpListener::bind(config.tcp_addr)?;
        let udp_socket = UdpSocket::bind(config.udp_addr)?;
        let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&udp_socket, 4 * 1024 * 1024);
        if let Err(error) =
            rustix::net::sockopt::set_socket_send_buffer_size(&udp_socket, 4 * 1024 * 1024)
        {
            warn!(%error, "unable to request host UDP send buffer");
        }
        match rustix::net::sockopt::socket_send_buffer_size(&udp_socket) {
            Ok(bytes) => info!(bytes, "effective host UDP send buffer"),
            Err(error) => warn!(%error, "cannot read effective host UDP send buffer"),
        }
        if let Err(error) = ferryx_rd_net::udp_gcm::configure_media_qos(&udp_socket, 34) {
            warn!(%error, "host media DSCP AF41 request failed");
        }
        udp_socket.set_nonblocking(true)?;
        let lockout = Arc::new(Mutex::new(BootstrapLockout::default()));
        let bootstrap_identity = config
            .bootstrap_pin
            .as_deref()
            .map(derive_bootstrap_identity)
            .transpose()?;
        let pairing_deadline = config
            .bootstrap_pin
            .as_ref()
            .map(|_| Instant::now() + config.pairing_window);
        if pairing_deadline.is_some() {
            lockout.lock().expect("lockout poisoned").begin_pairing();
        }
        let bound_tcp = tcp_listener.local_addr()?;
        let bound_udp = udp_socket.local_addr()?;
        let _advertisement = if advertise {
            match ferryx_rd_net::discovery::ServiceAdvertiser::start(
                &config.host_name,
                bound_tcp.port(),
                bound_udp.port(),
                bound_tcp,
            ) {
                Ok(adv) => {
                    tracing::info!(
                        host = %config.host_name,
                        tcp = %bound_tcp,
                        udp = %bound_udp,
                        "Started LAN discovery advertisement"
                    );
                    Some(adv)
                }
                Err(e) => {
                    tracing::warn!(
                        "Failed to start LAN discovery advertisement: {e}. Direct host connectivity remains usable."
                    );
                    None
                }
            }
        } else {
            None
        };
        let display_modes = Arc::new(DisplayModeRegistry::open(
            display_mode_backend(),
            config
                .pairing_store
                .path()
                .with_file_name(DISPLAY_MODE_RESTORE_FILE),
        ));
        let guests = Arc::new(GuestRegistry::with_store(config.pairing_store.clone()));
        #[cfg(target_os = "windows")]
        guests
            .set_secure_attention_handler(Arc::new(crate::service_windows::SecureAttentionBroker));
        Ok(Self {
            guests,
            config,
            tcp_listener,
            udp_socket,
            udp_recovery: Arc::default(),
            media_source,
            restart_factory,
            #[cfg(feature = "testing")]
            synthetic: None,
            #[cfg(feature = "testing")]
            withheld_capabilities: Capabilities::empty(),
            #[cfg(test)]
            synthetic_starts: None,
            lockout,
            pairing_deadline,
            bootstrap_identity,
            preauth_timeout: Duration::from_secs(10),
            session_stall_timeout: SESSION_STALL_TIMEOUT,
            _advertisement,
            #[cfg(all(test, target_os = "linux"))]
            prepared_admission_input: Mutex::new(None),
            #[cfg(all(target_os = "linux", test))]
            refuse_input_injection: std::sync::atomic::AtomicBool::new(false),
            display_modes,
            mic_hub: Arc::new(MicMixerHub::system()),
            #[cfg(target_os = "linux")]
            _display_lease: crate::capture_linux_x11::lease_managed_display(),
        })
    }

    /// Sends one `DisplayModeList` per display whose modes this host can change.
    fn send_display_modes(
        &self,
        stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
        displays: &[HostDisplay],
    ) -> Result<(), SessionError> {
        for host_display in displays {
            match self.display_modes.modes(&host_display.name) {
                Ok((mut set, changed)) => {
                    set.modes.truncate(MAX_DISPLAY_MODES);
                    send_tcp_control(
                        stream,
                        ControlMessage::DisplayModeList(DisplayModeList {
                            display_index: host_display.index,
                            custom_allowed: set.custom_allowed,
                            changed,
                            current: set.current,
                            modes: set.modes,
                        }),
                    )?;
                }
                Err(DisplayModeError::Unsupported) => {}
                Err(error) => {
                    debug!(%error, output = %host_display.name, "display modes unavailable")
                }
            }
        }
        Ok(())
    }

    pub fn is_advertising(&self) -> bool {
        self._advertisement.is_some()
    }

    pub fn tcp_addr(&self) -> Result<SocketAddr, SessionError> {
        Ok(self.tcp_listener.local_addr()?)
    }

    pub fn udp_addr(&self) -> Result<SocketAddr, SessionError> {
        Ok(self.udp_socket.local_addr()?)
    }

    pub fn serve(self) -> Result<(), SessionError> {
        self.serve_with_stop(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )))
    }

    pub fn serve_with_stop(
        self,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), SessionError> {
        self.tcp_listener.set_nonblocking(true)?;
        // The accept loop dispatches each connection to a dedicated thread so that
        // a stalled session or TLS handshake never parks the accept thread.
        let bound = self
            .tcp_listener
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_else(|_| "?".to_owned());
        crate::host_log(&format!("server: listening on {bound}"));
        let this = Arc::new(self);
        let active_connections = Arc::new(AtomicUsize::new(0));

        while !stop.load(Ordering::Relaxed) {
            SERVER_LOOP_ITERATIONS.fetch_add(1, Ordering::Relaxed);
            match this.tcp_listener.accept() {
                Ok((tcp, peer)) => {
                    if stop.load(Ordering::Relaxed) {
                        // The wake connection of `stop_server`, or a peer racing the stop.
                        break;
                    }
                    let admission_deadline = Instant::now() + this.preauth_timeout;
                    let mut count = active_connections.load(Ordering::Relaxed);
                    let admitted = loop {
                        if count >= MAX_CONCURRENT_CONNECTIONS {
                            break false;
                        }
                        match active_connections.compare_exchange_weak(
                            count,
                            count + 1,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        ) {
                            Ok(_) => break true,
                            Err(observed) => count = observed,
                        }
                    };
                    if !admitted {
                        warn!(
                            %peer,
                            max = MAX_CONCURRENT_CONNECTIONS,
                            "server: max concurrent connections reached; dropping connection"
                        );
                        continue;
                    }
                    let permit = ConnectionPermit(Arc::clone(&active_connections));
                    let server = Arc::clone(&this);
                    let stop_flag = Arc::clone(&stop);
                    let spawn_res = thread::Builder::new()
                        .name("ferryx-rd-host-session".into())
                        .spawn(move || {
                            let _permit = permit;
                            let _ = server.serve_connection(
                                tcp,
                                peer,
                                admission_deadline,
                                Some(stop_flag.as_ref()),
                            );
                        });
                    if let Err(error) = spawn_res {
                        warn!(%peer, %error, "server: failed to spawn session thread");
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    wait_for_connection(&this.tcp_listener, ACCEPT_IDLE_RECHECK)?;
                    continue;
                }
                Err(e) => return Err(SessionError::Io(e)),
            }
        }
        Ok(())
    }

    fn serve_connection(
        &self,
        tcp: TcpStream,
        peer: SocketAddr,
        admission_deadline: Instant,
        stop: Option<&AtomicBool>,
    ) -> Result<(), SessionError> {
        let accept_started = Instant::now();
        let _ = tcp.set_nonblocking(false);
        tcp.set_nodelay(true)?;
        SERVER_ACCEPTS.fetch_add(1, Ordering::Relaxed);
        crate::host_log(&format!("server: accepted {peer}"));
        let tls_server = ferryx_rd_net::tls_psk::TlsPskServer::new(self.current_psks()?)?;
        match tls_server.accept_stream_until(tcp, admission_deadline) {
            Ok(stream) => {
                SERVER_TLS_SUCCESSES.fetch_add(1, Ordering::Relaxed);
                crate::host_log(&format!(
                    "server: TLS established {peer} in {:?}",
                    accept_started.elapsed()
                ));
                let finished = Arc::new(AtomicBool::new(false));
                let _finished_guard = FinishedGuard(Arc::clone(&finished));
                let watch = Arc::new(SessionWatch::new(self.session_stall_timeout));
                let pipeline = PipelineSlot::default();
                let watchdog_finished = Arc::clone(&finished);
                let watchdog_watch = Arc::clone(&watch);
                let watchdog_pipeline = Arc::clone(&pipeline);
                let cloned_tcp = stream.ssl_stream().get_ref().try_clone()?;
                let timeout = watch.timeout();
                let poll = (timeout / 4).clamp(Duration::from_millis(50), Duration::from_secs(1));
                let watchdog_spawn = thread::Builder::new()
                    .name("ferryx-rd-host-watchdog".into())
                    .spawn(move || loop {
                        thread::sleep(poll);
                        let is_fin = watchdog_finished.load(Ordering::Relaxed);
                        let idle = watchdog_watch.idle(Instant::now());
                        if watchdog_should_abort(is_fin, idle, watchdog_watch.timeout()) {
                            warn!(
                                %peer,
                                ?idle,
                                "session watchdog aborted a stalled session"
                            );
                            let _ = cloned_tcp.shutdown(std::net::Shutdown::Both);
                            watchdog_watch.abort();
                            // Shutting down the socket cannot interrupt a thread
                            // parked in an unrelated syscall, so its pipeline is
                            // stopped here instead of waiting for that thread to
                            // unwind and drop it.
                            stop_pipeline(&watchdog_pipeline);
                            break;
                        }
                        if is_fin {
                            break;
                        }
                    });
                if let Err(error) = watchdog_spawn {
                    warn!(%peer, %error, "server: failed to spawn watchdog thread");
                }
                if let Err(error) = self.handle_connection(
                    stream,
                    peer,
                    admission_deadline,
                    stop,
                    &watch,
                    &pipeline,
                ) {
                    crate::host_log(&format!(
                        "server: connection ended {peer} after {:?}: {error}",
                        accept_started.elapsed()
                    ));
                    tracing::warn!(%error, "connection ended with an error");
                }
            }
            Err(error) => {
                crate::host_log(&format!(
                    "server: TLS failed {peer} after {:?}: {error}",
                    accept_started.elapsed()
                ));
                let locked = self
                    .lockout
                    .lock()
                    .expect("lockout poisoned")
                    .record_failure(Instant::now());
                if locked {
                    tracing::warn!("bootstrap TLS path locked after repeated failures");
                }
            }
        }
        Ok(())
    }

    pub fn serve_n(&self, connection_count: usize) -> Result<(), SessionError> {
        for _ in 0..connection_count {
            self.serve_next()?;
        }
        Ok(())
    }

    fn serve_next(&self) -> Result<(), SessionError> {
        let (tcp, peer) = self.tcp_listener.accept()?;
        let admission_deadline = Instant::now() + self.preauth_timeout;
        tcp.set_nodelay(true)?;
        let tls_server = TlsPskServer::new(self.current_psks()?)?;
        match tls_server.accept_stream_until(tcp, admission_deadline) {
            Ok(stream) => {
                let watch = SessionWatch::new(self.session_stall_timeout);
                let pipeline = PipelineSlot::default();
                self.handle_connection(stream, peer, admission_deadline, None, &watch, &pipeline)
            }
            Err(error) => {
                let locked = self
                    .lockout
                    .lock()
                    .expect("lockout poisoned")
                    .record_failure(Instant::now());
                if locked {
                    warn!("bootstrap TLS path locked after repeated failures");
                }
                Err(SessionError::Tls(error))
            }
        }
    }

    fn current_psks(&self) -> Result<Vec<PskIdentity>, SessionError> {
        let mut psks = self
            .config
            .pairing_store
            .load_all()?
            .into_iter()
            .filter(|record| {
                self.config
                    .pairing_store
                    .authorization(&record.id)
                    .is_ok_and(|(trust, _)| guests::valid_trust(trust, unix_ms_u64()))
            })
            .map(|record| PskIdentity::pairing(&record.id, &record.key))
            .collect::<Result<Vec<_>, _>>()?;
        let pairing_active = self
            .pairing_deadline
            .is_some_and(|deadline| Instant::now() < deadline)
            && self
                .lockout
                .lock()
                .expect("lockout poisoned")
                .is_allowed(Instant::now());
        if pairing_active {
            if let Some(identity) = &self.bootstrap_identity {
                psks.push(identity.clone());
            }
        }
        if psks.is_empty() {
            let mut disabled_key = [0_u8; 32];
            rand::rng().fill_bytes(&mut disabled_key);
            psks.push(PskIdentity::new("maho-disabled", disabled_key.to_vec())?);
        }
        Ok(psks)
    }

    fn is_pairing_active(&self) -> bool {
        self.pairing_deadline
            .is_some_and(|deadline| Instant::now() < deadline)
            && self
                .lockout
                .lock()
                .expect("lockout poisoned")
                .is_allowed(Instant::now())
    }

    fn handle_connection(
        &self,
        mut stream: ferryx_rd_net::TlsPskStream<TcpStream>,
        tcp_peer: SocketAddr,
        admission_deadline: Instant,
        stop: Option<&std::sync::atomic::AtomicBool>,
        watch: &SessionWatch,
        pipeline: &PipelineSlot,
    ) -> Result<(), SessionError> {
        stream
            .ssl_stream_mut()
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(5)))?;
        let negotiated_identity = stream
            .negotiated_identity()
            .and_then(|identity| std::str::from_utf8(identity).ok())
            .unwrap_or_default()
            .to_owned();
        // The handshake must name the pairing of this TLS identity, so this holds for the session.
        let share = negotiated_identity
            .strip_prefix(PAIRING_IDENTITY_PREFIX)
            .is_some_and(guests::is_share_pairing);
        if share && !tcp_peer.ip().to_canonical().is_loopback() {
            return Err(SessionError::ShareRequiresRelay);
        }
        let mut state = SessionState::PreAuth;
        let mut granted_pairing_id: Option<String> = None;
        let mut provisional: Option<PairingRecord> = None;
        let mut session_trust = PairingTrust::GuestOnce;
        let mut peer_caps = Capabilities::empty();
        let mut guest_guard = None;
        let mut display_lease = None;
        let mut guest_commands: Option<Receiver<GuestCommand>> = None;
        let mut active_guest: Option<GuestSession> = None;
        // Platform probes (uinput, clipboard tools) are costly; resolve once per connection.
        let host_caps = offered_capabilities(share);
        #[cfg(feature = "testing")]
        let host_caps =
            Capabilities::from_bits_retain(host_caps.bits() & !self.withheld_capabilities.bits());
        let mut grant_permissions = self.permission_ceiling(host_caps, true);
        let mut effective_permissions = self.permission_ceiling(host_caps, false);
        // Who owns input, and the grant before that takes anything away.
        let mut control = ControlOwnerChanged::default();
        let mut granted_permissions = effective_permissions;
        let audio_allowed = Arc::new(AtomicBool::new(false));
        let mut c2h_cipher = None;
        let mut h2c_cipher = None;
        let mut udp_peer = None;
        let mut direct_path = direct_path::DirectPathHost::default();
        // The sender thread's destination, shared so a direct path switch moves its media.
        let mut sender_peer: Option<Arc<Mutex<SocketAddr>>> = None;
        let mut input_order = ferryx_rd_proto::InputOrder::default();
        let mut media_receiver: Option<Receiver<MediaEvent>> = None;
        #[cfg(not(any(all(target_os = "macos", not(test)), all(target_os = "linux", test))))]
        let display = self.config.display;
        #[cfg(all(target_os = "linux", not(test)))]
        let output_name = self.config.output_name.clone();
        #[cfg(all(target_os = "linux", test))]
        let prepared_input = tests::admission_input(self);
        // `config.display` is probed once when the host binds, so a resolution change
        // since then would map every pointer event into a stale rectangle. Read the
        // live output per connection and keep the bind-time geometry as the fallback.
        #[cfg(all(target_os = "macos", not(test)))]
        let display = self.probe_initial_mac_display();
        #[cfg(target_os = "windows")]
        let live_target = self.media_source.output_target();
        let create_input = move || -> Result<PlatformInput, SessionError> {
            #[cfg(target_os = "macos")]
            let input = InputInjector::with_origin(
                display.logical_width as f32,
                display.logical_height as f32,
                display.desktop_x as f32,
                display.desktop_y as f32,
            );
            #[cfg(target_os = "windows")]
            let input = {
                let target = live_target.unwrap_or(TargetDisplay {
                    x: display.desktop_x,
                    y: display.desktop_y,
                    width: display.pixel_width,
                    height: display.pixel_height,
                });
                WindowsInputInjector::new(Some(target)).map_err(SessionError::Io)?
            };
            #[cfg(all(target_os = "linux", not(test)))]
            let input = {
                let effective = reprobe_output_name(output_name.as_deref());
                let geometry =
                    probe_linux_input_geometry(effective.as_deref()).unwrap_or_else(|| {
                        crate::inject_linux::OutputGeometry::single_output(
                            display.pixel_width,
                            display.pixel_height,
                        )
                    });
                LinuxInputInjector::new(geometry).map_err(SessionError::Io)?
            };
            #[cfg(all(target_os = "linux", test))]
            let input = prepared_input.map_err(SessionError::Io)?;
            Ok(input)
        };
        // A synthetic test host records accepted input instead of driving a
        // platform injector, so its contract tests need no uinput access,
        // accessibility permission or display.
        #[cfg(feature = "testing")]
        let input = match &self.synthetic {
            Some(observer) if observer.refuses_input => InputDispatch::start(|| {
                Err(SessionError::Io(io::ErrorKind::PermissionDenied.into()))
            })?,
            Some(observer) => InputDispatch::start_recording(Arc::clone(observer))?,
            None => InputDispatch::start(create_input)?,
        };
        #[cfg(not(feature = "testing"))]
        let input = InputDispatch::start(create_input)?;
        effective_permissions = input.limit(effective_permissions);
        // Establish the diagnostic clock before any session-local timestamps.
        let _trace = host_trace::enabled();
        let session_origin = Instant::now();
        info!(identity = negotiated_identity, peer = %tcp_peer, "TLS-PSK session established");
        let mut last_pong = Instant::now();
        let mut next_ping = Instant::now() + HEARTBEAT_INTERVAL;
        let mut stop_sender_tx = None;
        let (nack_tx, nack_rx) = mpsc::sync_channel(32);
        let mut nack_rx = Some(nack_rx);
        let mut swap_tx: Option<mpsc::Sender<(Receiver<MediaEvent>, u32, u32)>> = None;
        let mut stream_dims = (
            self.config.display.pixel_width,
            self.config.display.pixel_height,
        );
        let mut sender_thread = None;
        // Terminal status of the media pipeline. One bounded slot so a dying
        // sender thread reports its exit reason without ever blocking on this channel.
        let (media_status_tx, media_status_rx) = mpsc::sync_channel::<Option<String>>(1);
        let mut last_media_error: Option<String> = None;
        let (cursor_shape_tx, cursor_shape_rx) = mpsc::sync_channel::<CursorShape>(16);
        let mut active_bitrate = self.config.bitrate;
        let idr_limiter = Arc::new(crate::idr::ForcedIdrLimiter::default());
        // Client ABR owns the encoder rate and its floor; transport bounds queues.
        let transport_bitrate = Arc::new(AtomicU64::new(u64::from(active_bitrate)));
        let mut topology = self.displays();
        let mut selected_output = self.config.output_name.clone().or_else(|| {
            topology
                .iter()
                .find(|d| d.primary)
                .or(topology.first())
                .map(|d| d.name.clone())
        });
        let mut active_scale = 1000u16;
        let mut active_fps = self.config.frames_per_second.max(1);
        // The sender thread sizes its frame backlog from the live frame rate.
        let sender_fps = Arc::new(AtomicU32::new(active_fps));
        let mut active_codec = StreamCodecPreference::Auto;
        #[cfg(target_os = "macos")]
        let mut pending_mac: Option<PendingMacPipeline> = None;
        #[cfg(target_os = "macos")]
        let mut mac_recovery = MacRecoveryBudget::default();
        #[cfg(target_os = "macos")]
        let mut mac_deferred = DeferredMacChanges::default();
        #[cfg(target_os = "macos")]
        let mut mac_input_display = display;
        let mut topology_check = Instant::now() + Duration::from_secs(2);
        let mut sleep_guard = None;
        let mut clipboard_sync = false;
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let mut image_assembly = crate::clipboard_image::Assembly::default();
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let mut text_assembly = ClipboardTextAssembly::default();
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let mut image_id = 0u32;
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let mut text_transfer_id = 0u32;
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        let mut clipboard_schedule = ClipboardPollSchedule::new(Instant::now());
        #[cfg(target_os = "windows")]
        let mut clipboard = Some(crate::WindowsClipboard::new());
        #[cfg(target_os = "linux")]
        let clipboard = crate::clipboard_linux::LinuxClipboard::new().ok();
        #[cfg(target_os = "macos")]
        let mut clipboard: Option<crate::clipboard_macos::MacClipboard> = None;
        // Display enumeration (`hyprctl`, DXGI) and the Linux clipboard's
        // subprocesses run here instead of on the thread that drains input.
        #[cfg(target_os = "linux")]
        let mut probes = ProbeWorker::spawn(self.display_probe(), clipboard)?;
        #[cfg(target_os = "windows")]
        let mut probes = ProbeWorker::spawn(self.display_probe())?;
        // The last TLS read returned a frame, so more may already be buffered.
        let mut control_read_backlog = false;
        let mut peer_has_stream_options = false;
        let mut last_sent_policy = self.config.host_policy();
        let mut input_disabled_warned = false;
        // Present only when both sides negotiated MIC_UPLINK.
        let mut mic: Option<MicGuest> = None;
        let mut mic_enabled = false;
        let mut mic_status_sent: Option<(bool, u64)> = None;
        let mut next_mic_stats = Instant::now();

        let result = (|| -> Result<(), SessionError> {
            // If authenticated and media_receiver is set, we run UDP sending in a dedicated thread to avoid TCP blocking it.
            loop {
                watch.tick(Instant::now());
                while let Ok(ack) = input.acks.try_recv() {
                    send_tcp_control(&mut stream, ControlMessage::InputAck(ack))?;
                }
                if watch.is_aborted() {
                    warn!(peer = %tcp_peer, "session watchdog aborted a stalled session");
                    break;
                }
                if stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Relaxed)) {
                    if state == SessionState::Authenticated {
                        send_session_end(&mut stream, peer_caps, SessionEndReason::HostStopped)?;
                    }
                    info!(peer = %tcp_peer, "host stop requested; closing connection");
                    break;
                }
                #[cfg(target_os = "macos")]
                if let Some(readiness) = pending_mac
                    .as_ref()
                    .and_then(|pending| pending.handle.readiness())
                {
                    let mut pending = pending_mac.take().expect("pending pipeline exists");
                    match readiness {
                        Err(error) => {
                            pending.handle.stop();
                            if let Some(response) = &pending.response {
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::StreamConfigReject(StreamConfigurationReject {
                                        request_id: response.request_id,
                                        reason: StreamConfigurationErrorCode::RejectedByPeer,
                                        message: error,
                                    }),
                                )?;
                            } else {
                                let _ = send_tcp_control(
                                    &mut stream,
                                    ControlMessage::StreamConfigError(
                                        ferryx_rd_proto::StreamConfigurationError {
                                            request_id: 0,
                                            error_code:
                                                StreamConfigurationErrorCode::RejectedByPeer,
                                            message: format!("capture-failed: {error}"),
                                        },
                                    ),
                                );
                                return Err(SessionError::Io(io::Error::other(error)));
                            }
                        }
                        Ok(()) => {
                            if pending.response.is_none() {
                                mac_recovery.ready(Instant::now());
                            }
                            let actual_codec = pending.handle.codec();
                            pending.restart.codec = actual_codec;
                            if let Some(response) = pending.response.as_mut() {
                                response.codec = actual_codec;
                            }
                            while media_status_rx.try_recv().is_ok() {}
                            mac_deferred.replaced();
                            let restart = &pending.restart;
                            let (_, empty) = mpsc::sync_channel(1);
                            let rx = std::mem::replace(&mut pending.receiver, empty);
                            if let Some(tx) = &swap_tx {
                                tx.send((rx, restart.width, restart.height))
                                    .map_err(|_| SessionError::MediaStopped)?;
                            } else {
                                media_receiver = Some(rx);
                                stream_dims = (restart.width, restart.height);
                            }
                            let old = pipeline
                                .lock()
                                .expect("pipeline slot poisoned")
                                .replace(pending.handle);
                            if let Some(mut old) = old {
                                old.stop();
                            }
                            active_bitrate = restart.bitrate;
                            transport_bitrate.store(u64::from(active_bitrate), Ordering::Release);
                            selected_output = restart.output_name.clone();
                            active_scale = restart.scale_permille;
                            active_fps = restart.fps;
                            sender_fps.store(active_fps, Ordering::Release);
                            active_codec = restart.codec;
                            if let Some(info) = restart
                                .output_name
                                .as_deref()
                                .and_then(|id| id.parse().ok())
                                .and_then(|id| ScreenCapture::display_info_for(id).ok())
                            {
                                // The topology check must not reset the input again.
                                mac_input_display = info;
                                input.dispatch(move |input| {
                                    reset_input(input);
                                    *input = InputInjector::with_origin(
                                        info.logical_width as f32,
                                        info.logical_height as f32,
                                        info.desktop_x as f32,
                                        info.desktop_y as f32,
                                    );
                                })?;
                            }
                            if let Some(response) = pending.response {
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::StreamOptionsActive(response),
                                )?;
                            } else if peer_has_stream_options {
                                // A recovery restart (lost display, mode change) may change the
                                // size, so the client learns it the way the other platforms tell it.
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::StreamOptionsActive(StreamOptionsActive {
                                        request_id: 0,
                                        width: restart.width,
                                        height: restart.height,
                                        fps: restart.fps as u16,
                                        codec: restart.codec,
                                        display_index: topology
                                            .iter()
                                            .find(|d| Some(&d.name) == selected_output.as_ref())
                                            .map_or(0, |d| d.index),
                                        bitrate: restart.bitrate,
                                    }),
                                )?;
                            }
                        }
                    }
                }
                #[cfg(target_os = "macos")]
                if active_codec == StreamCodecPreference::Auto {
                    let codec = pipeline
                        .lock()
                        .expect("pipeline slot poisoned")
                        .as_ref()
                        .and_then(|handle| {
                            (handle.readiness() == Some(Ok(()))).then(|| handle.codec())
                        });
                    if let Some(codec) = codec {
                        active_codec = codec;
                        if peer_has_stream_options {
                            send_tcp_control(
                                &mut stream,
                                ControlMessage::StreamOptionsActive(StreamOptionsActive {
                                    request_id: 0,
                                    width: stream_dims.0,
                                    height: stream_dims.1,
                                    fps: active_fps as u16,
                                    codec,
                                    display_index: topology
                                        .iter()
                                        .find(|display| {
                                            Some(&display.name) == selected_output.as_ref()
                                        })
                                        .map_or(0, |display| display.index),
                                    bitrate: active_bitrate,
                                }),
                            )?;
                        }
                    }
                }
                // Observe media termination before reading control, so a queued
                // orderly Disconnect wins over the sender's terminal status.
                let media_status = media_status_rx.try_recv().ok();
                if let Some(Some(reason)) = &media_status {
                    last_media_error = Some(reason.clone());
                }
                let media_failed = media_status.is_some();
                #[cfg(target_os = "macos")]
                let media_failed =
                    mac_deferred.take_media_failure(pending_mac.is_some(), media_failed);
                #[cfg(target_os = "macos")]
                mac_recovery.observe_health(Instant::now(), media_failed);
                let read = if state == SessionState::Authenticated {
                    // Wait on the control socket and the UDP lane together, so input and
                    // NACKs drained below never sit behind a 5 ms blocking TLS read.
                    let read = if control_read_backlog {
                        read_frame_nonblocking(&mut stream)
                    } else {
                        let udp_lane = (peer_caps.contains(Capabilities::FEC_NACK)
                            || peer_caps.contains(Capabilities::UDP_INPUT)
                            || direct_path::echo_negotiated(host_caps, peer_caps)
                            || mic.is_some())
                            && udp_peer.is_some()
                            && c2h_cipher.is_some();
                        if stream.read_needs_write()
                            || stream.ssl_stream().ssl().pending() > 0
                            || control_socket_ready(
                                stream.ssl_stream().get_ref(),
                                udp_lane.then_some(&self.udp_socket),
                                CONTROL_READ_WAIT,
                            )
                        {
                            stream.read_frame_step()
                        } else {
                            Ok(None)
                        }
                    };
                    control_read_backlog = matches!(read, Ok(Some(_)));
                    read
                } else {
                    stream.read_frame_until(admission_deadline)
                };
                let packet = match read {
                    Ok(packet) => packet,
                    Err(TlsPskError::Io(error))
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                    {
                        None
                    }
                    Err(TlsPskError::Io(error))
                        if matches!(
                            error.kind(),
                            io::ErrorKind::UnexpectedEof
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::BrokenPipe
                        ) || error
                            .get_ref()
                            .and_then(|cause| cause.downcast_ref::<openssl::ssl::Error>())
                            .is_some_and(|ssl_err| {
                                ssl_err.code() == openssl::ssl::ErrorCode::SYSCALL
                            }) =>
                    {
                        warn!(%error, "read_frame saw EOF/reset/broken pipe, closing connection");
                        break;
                    }
                    Err(error) => {
                        warn!(%error, "read_frame failed with error, terminating connection");
                        return Err(SessionError::Tls(error));
                    }
                };
                // Decoded once here; the dispatch below reuses it.
                let mut early_control = None;
                if state == SessionState::Authenticated {
                    if let Some(packet) = &packet {
                        let (header, payload) = split_packet(packet)?;
                        if header.packet_type == PacketType::Control {
                            let control = ControlMessage::decode(payload)?;
                            if matches!(
                                control,
                                ControlMessage::Disconnect | ControlMessage::StopStream
                            ) {
                                break;
                            }
                            early_control = Some(control);
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                let audio_error = pipeline
                    .lock()
                    .expect("pipeline slot poisoned")
                    .as_ref()
                    .and_then(|handle| handle.take_audio_error());
                #[cfg(target_os = "linux")]
                if let Some(error) = audio_error {
                    send_tcp_control(
                        &mut stream,
                        ControlMessage::StreamConfigError(
                            ferryx_rd_proto::StreamConfigurationError {
                                request_id: 0,
                                error_code: StreamConfigurationErrorCode::RejectedByPeer,
                                message: format!(
                                    "audio-unavailable: {error}; retrying audio capture"
                                ),
                            },
                        ),
                    )?;
                }
                // Probe results are applied here, on the control thread, in the
                // order the worker produced them.
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                let mut probed_displays = None;
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                while let Some(result) = probes.try_result() {
                    match result {
                        ProbeResult::Displays(_, displays) => probed_displays = Some(displays),
                        #[cfg(target_os = "linux")]
                        ProbeResult::ClipboardText(polled) => {
                            if clipboard_sync && effective_permissions.clipboard {
                                report_clipboard_text(
                                    &mut stream,
                                    polled,
                                    peer_caps,
                                    host_caps,
                                    &mut text_transfer_id,
                                )?;
                            }
                        }
                        #[cfg(target_os = "linux")]
                        ProbeResult::ClipboardImage(polled) => {
                            if clipboard_sync
                                && effective_permissions.clipboard
                                && peer_caps.contains(Capabilities::CLIPBOARD_IMAGE)
                                && host_caps.contains(Capabilities::CLIPBOARD_IMAGE)
                            {
                                report_clipboard_image(&mut stream, &mut image_id, polled)?;
                            }
                        }
                    }
                }
                // Checked independently of UDP registration: a media pipeline that
                // died must end the session instead of serving heartbeats forever.
                // A failed pipeline needs the topology now; the periodic check runs
                // on the probe worker where one exists.
                #[cfg(any(target_os = "linux", target_os = "windows"))]
                let probed = if media_failed {
                    probes.discard_displays();
                    Some(self.displays())
                } else {
                    if state == SessionState::Authenticated && Instant::now() >= topology_check {
                        topology_check = Instant::now() + Duration::from_secs(2);
                        probes.request_displays()?;
                    }
                    probed_displays
                };
                #[cfg(not(any(target_os = "linux", target_os = "windows")))]
                let probed = (media_failed
                    || (state == SessionState::Authenticated && Instant::now() >= topology_check))
                    .then(|| self.displays());
                if let Some(displays) = probed {
                    topology_check = Instant::now() + Duration::from_secs(2);
                    let disappeared = selected_output
                        .as_ref()
                        .is_some_and(|name| !displays.iter().any(|d| &d.name == name));
                    #[cfg(not(target_os = "macos"))]
                    if media_failed && !disappeared {
                        return Err(SessionError::MediaStopped);
                    }
                    // A display mode change resizes the captured display; capture restarts at
                    // the new size the same way it recovers from a lost display.
                    let size_of = |list: &[HostDisplay]| {
                        list.iter()
                            .find(|d| Some(&d.name) == selected_output.as_ref())
                            .map(|d| (d.width, d.height))
                    };
                    let resized = !disappeared && size_of(&topology) != size_of(&displays);
                    if peer_has_stream_options && displays != topology {
                        if peer_caps.contains(Capabilities::DISPLAY_MODE) {
                            self.send_display_modes(&mut stream, &displays)?;
                        }
                        send_tcp_control(
                            &mut stream,
                            ControlMessage::HostDisplayList(HostDisplayList {
                                displays: displays.clone(),
                            }),
                        )?;
                    }
                    topology = displays;
                    // Moving a display or changing its scale shifts where clicks land
                    // without always changing the captured size.
                    #[cfg(target_os = "macos")]
                    if let Some(info) = selected_output
                        .as_deref()
                        .and_then(|id| id.parse().ok())
                        .and_then(|id| ScreenCapture::display_info_for(id).ok())
                        .filter(|info| *info != mac_input_display)
                    {
                        mac_input_display = info;
                        input.dispatch(move |input| {
                            reset_input(input);
                            *input = InputInjector::with_origin(
                                info.logical_width as f32,
                                info.logical_height as f32,
                                info.desktop_x as f32,
                                info.desktop_y as f32,
                            );
                        })?;
                    }
                    #[cfg(target_os = "macos")]
                    let resized = if let Some(pending) = &pending_mac {
                        let restart = &pending.restart;
                        mac_deferred.resized = topology
                            .iter()
                            .find(|d| Some(&d.name) == restart.output_name.as_ref())
                            .is_some_and(|d| {
                                scaled_stream_size(d, restart.scale_permille)
                                    != (restart.width, restart.height)
                            });
                        continue;
                    } else {
                        std::mem::take(&mut mac_deferred.resized) || resized
                    };
                    if media_failed || disappeared || resized {
                        let send_fatal_capture_error =
                            |stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>, detail: &str| {
                                let _ = send_tcp_control(
                                    stream,
                                    ControlMessage::StreamConfigError(
                                        ferryx_rd_proto::StreamConfigurationError {
                                            request_id: 0,
                                            error_code:
                                                StreamConfigurationErrorCode::RejectedByPeer,
                                            message: format!("capture-failed: {detail}"),
                                        },
                                    ),
                                );
                            };
                        let Some(factory) = &self.restart_factory else {
                            if media_failed {
                                if let Some(detail) = last_media_error.as_deref() {
                                    send_fatal_capture_error(&mut stream, detail);
                                }
                                return Err(SessionError::MediaStopped);
                            }
                            continue;
                        };
                        let Some(display) = topology
                            .iter()
                            .find(|d| Some(&d.name) == selected_output.as_ref())
                            .or_else(|| topology.iter().find(|d| d.primary))
                            .or(topology.first())
                        else {
                            if let Some(detail) = last_media_error.as_deref() {
                                send_fatal_capture_error(&mut stream, detail);
                            }
                            return Err(SessionError::MediaStopped);
                        };
                        let (width, height) = scaled_stream_size(display, active_scale);
                        let restart = StreamRestart {
                            width,
                            height,
                            scale_permille: active_scale,
                            fps: active_fps,
                            codec: active_codec,
                            output_name: Some(display.name.clone()),
                            bitrate: active_bitrate,
                        };
                        let (tx, rx) = mpsc::sync_channel(SESSION_MEDIA_QUEUE_DEPTH);
                        let source = factory(&restart);
                        #[cfg(target_os = "macos")]
                        let handle = if media_failed || disappeared {
                            match mac_recovery.start(source.as_ref(), tx) {
                                Ok(handle) => handle,
                                Err(error) => {
                                    let detail = last_media_error
                                        .as_deref()
                                        .map(|cause| format!("{cause} ({error})"))
                                        .unwrap_or_else(|| error.to_string());
                                    send_fatal_capture_error(&mut stream, &detail);
                                    return Err(error);
                                }
                            }
                        } else {
                            // A healthy stream changing size is not a failed capture.
                            source.start_with_capabilities(tx, peer_caps)?
                        };
                        #[cfg(not(target_os = "macos"))]
                        let handle = source.start_with_capabilities(tx, peer_caps)?;
                        #[cfg(target_os = "macos")]
                        {
                            if let Some(mut previous) = pending_mac.take() {
                                previous.handle.stop();
                            }
                            pending_mac = Some(PendingMacPipeline {
                                handle,
                                receiver: rx,
                                restart,
                                response: None,
                            });
                            continue;
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            active_codec = handle.codec();
                            if let Err(error) = handle.force_key_frame() {
                                warn!(%error, "failed to force key frame on restarted media pipeline");
                            }
                            if let Some(tx) = &swap_tx {
                                tx.send((rx, width, height))
                                    .map_err(|_| SessionError::MediaStopped)?;
                            } else {
                                media_receiver = Some(rx);
                                stream_dims = (width, height);
                            }
                            let old = pipeline
                                .lock()
                                .expect("pipeline slot poisoned")
                                .replace(handle);
                            if let Some(mut old) = old {
                                old.stop();
                            }
                            selected_output = Some(display.name.clone());
                            #[cfg(target_os = "linux")]
                            if let Some(geometry) =
                                probe_linux_input_geometry(selected_output.as_deref())
                            {
                                input.dispatch(move |input| {
                                    if let Err(error) = input.update_geometry(geometry) {
                                        warn!(%error, "input geometry update failed");
                                    }
                                })?;
                            }
                            #[cfg(target_os = "windows")]
                            if let Some(target) = source.output_target() {
                                input.dispatch(move |input| {
                                    input.update_target(target);
                                    if let Err(error) = input.refresh_virtual_desktop() {
                                        warn!(%error, "input desktop refresh failed");
                                    }
                                })?;
                            }
                            #[cfg(target_os = "macos")]
                            if let Some(info) = selected_output
                                .as_deref()
                                .and_then(|id| id.parse().ok())
                                .and_then(|id| ScreenCapture::display_info_for(id).ok())
                            {
                                input.dispatch(move |input| {
                                    reset_input(input);
                                    *input = InputInjector::with_origin(
                                        info.logical_width as f32,
                                        info.logical_height as f32,
                                        info.desktop_x as f32,
                                        info.desktop_y as f32,
                                    );
                                })?;
                            }
                            if peer_has_stream_options {
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::StreamOptionsActive(StreamOptionsActive {
                                        request_id: 0,
                                        width,
                                        height,
                                        fps: active_fps as u16,
                                        codec: active_codec,
                                        display_index: display.index,
                                        bitrate: active_bitrate,
                                    }),
                                )?;
                            }
                        }
                    }
                }
                if state != SessionState::Authenticated {
                    let remaining = admission_deadline
                        .checked_duration_since(Instant::now())
                        .filter(|remaining| !remaining.is_zero())
                        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))?;
                    stream
                        .ssl_stream()
                        .get_ref()
                        .set_write_timeout(Some(remaining))?;
                }
                if state == SessionState::Authenticated {
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    if !effective_permissions.clipboard {
                        image_assembly.cancel();
                    }
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    image_assembly.expire(Instant::now());
                    let mut end = None;
                    let mut to_release = Vec::new();
                    let mut others_released = None;
                    if let Some(commands) = &guest_commands {
                        while let Ok(command) = commands.try_recv() {
                            match command {
                                GuestCommand::End(reason) => {
                                    end = Some(reason);
                                    break;
                                }
                                GuestCommand::Status(status)
                                    if peer_caps.contains(Capabilities::HOST_STATUS) =>
                                {
                                    send_tcp_control(
                                        &mut stream,
                                        ControlMessage::HostStatus(status),
                                    )?
                                }
                                GuestCommand::Permissions(permissions) => {
                                    grant_permissions = permissions
                                }
                                GuestCommand::Control { change, handover } => {
                                    match handover {
                                        Handover::Release(held) => to_release.push(held),
                                        Handover::Await(released) => {
                                            others_released = Some(released)
                                        }
                                    }
                                    // A guest that owned input from the start was told so then.
                                    if change != control
                                        && peer_caps.contains(Capabilities::CONTROL_OWNERSHIP)
                                    {
                                        send_tcp_control(
                                            &mut stream,
                                            ControlMessage::ControlOwnerChanged(change.clone()),
                                        )?;
                                    }
                                    control = change;
                                }
                                _ => {}
                            }
                        }
                    }
                    if let PairingTrust::GuestExpiring { expires_at_unix_ms } = session_trust {
                        if unix_ms_u64() >= expires_at_unix_ms {
                            end = Some(SessionEndReason::GuestExpired);
                        }
                    }
                    if let Some(reason) = end {
                        send_session_end(&mut stream, peer_caps, reason)?;
                        break;
                    }
                    let granted = input.limit(guests::intersect(
                        grant_permissions,
                        self.permission_ceiling(host_caps, clipboard_sync),
                    ));
                    let may_control = guests::may_control(granted);
                    if may_control != guests::may_control(granted_permissions) {
                        let guest = active_guest.as_ref().ok_or(SessionError::PreAuth)?;
                        self.guests.set_may_control(&guest.id, may_control);
                    }
                    let current = guests::under_control(granted, &control);
                    let announce = announced_permissions(peer_caps, granted, current)
                        != announced_permissions(
                            peer_caps,
                            granted_permissions,
                            effective_permissions,
                        );
                    granted_permissions = granted;
                    if !to_release.is_empty()
                        || (effective_permissions.keyboard && !current.keyboard)
                        || (effective_permissions.mouse && !current.mouse)
                        || (effective_permissions.gamepad && !current.gamepad)
                    {
                        input.dispatch(move |input| {
                            reset_input(input);
                            drop(to_release);
                        })?;
                    }
                    if current != effective_permissions {
                        effective_permissions = current;
                        audio_allowed.store(current.audio, Ordering::SeqCst);
                    }
                    if let Some(released) = others_released.filter(|_| control.is_you) {
                        // The previous owner's held keys go up before this guest's input is read;
                        // a stuck session cannot hold the handover up for long.
                        let _ = released.recv_timeout(CONTROL_HANDOVER_TIMEOUT);
                    }
                    if announce {
                        send_permissions(
                            &mut stream,
                            peer_caps,
                            announced_permissions(peer_caps, granted, current),
                        )?;
                    }
                    if let Some(mic) = mic.as_mut() {
                        let granted = self.config.allow_microphone.load(Ordering::SeqCst);
                        mic.set_active(granted && mic_enabled);
                        let generation = self.mic_hub.generation();
                        // Nothing to say until the first probe answers; the loop asks again.
                        if mic_status_sent != Some((granted, generation))
                            && self.mic_hub.status_ready()
                        {
                            send_tcp_control(
                                &mut stream,
                                ControlMessage::MicStatus(self.mic_hub.status(granted)),
                            )?;
                            mic_status_sent = Some((granted, generation));
                        }
                        let now = Instant::now();
                        if mic.is_active() && now >= next_mic_stats {
                            next_mic_stats = now + MIC_STATS_INTERVAL;
                            if let Some(playout) = mic.playout() {
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::MicStats(playout.mic_stats(session_origin)),
                                )?;
                            }
                        }
                    }
                    // UDP_INPUT sessions demultiplex registered traffic and preserve
                    // unknown endpoints in the shared admission inbox; legacy sessions
                    // still stop receiving after discovery.
                    if udp_peer.is_none() {
                        self.discover_udp_peer(tcp_peer, &mut udp_peer, c2h_cipher.as_mut())?;
                    }
                    if direct_path.answering() {
                        let answer = direct_path.poll_answer(
                            &self.udp_socket,
                            &mut self
                                .udp_recovery
                                .lock()
                                .expect("UDP recovery routes poisoned"),
                            ferryx_rd_net::direct_path::stun_servers_nonblocking,
                            Instant::now(),
                        )?;
                        if let Some(answer) = answer {
                            send_tcp_control(
                                &mut stream,
                                ControlMessage::DirectPathCandidates(answer),
                            )?;
                        }
                    }
                    if let (Some(_), Some(cipher)) = (udp_peer, c2h_cipher.as_mut()) {
                        if let Some(choice) =
                            self.discover_direct_path(&mut direct_path, cipher, Instant::now())?
                        {
                            self.switch_to_direct_path(
                                &mut stream,
                                &mut direct_path,
                                &mut udp_peer,
                                sender_peer.as_ref(),
                                choice,
                            )?;
                        }
                    }
                    // One reader and one c2h cipher serve every registered-peer
                    // datagram type, so NACKs and input batches cannot steal each
                    // other's packets or advance the replay window separately.
                    let recovery = peer_caps.contains(Capabilities::FEC_NACK);
                    let input_lane = peer_caps.contains(Capabilities::UDP_INPUT);
                    // Echo requests arrive from the registered peer once media moved there.
                    let echo = direct_path::echo_negotiated(host_caps, peer_caps);
                    if recovery || input_lane || echo || mic.is_some() {
                        if let (Some(peer), Some(cipher)) = (udp_peer, c2h_cipher.as_mut()) {
                            self.receive_udp_datagrams(
                                peer,
                                cipher,
                                recovery.then_some(&nack_tx),
                                input_lane.then_some(udp_input::UdpInputSink {
                                    order: &mut input_order,
                                    input: &input,
                                    echo: peer_caps.contains(Capabilities::INPUT_ECHO),
                                    permissions: effective_permissions,
                                }),
                                echo.then_some(&mut direct_path),
                                mic.as_mut(),
                            )?;
                        }
                    }
                    if sender_thread.is_none() {
                        if let (Some(_), Some(peer)) = (&media_receiver, udp_peer) {
                            let mut receiver = media_receiver.take().unwrap();
                            let udp_socket = self.udp_socket.try_clone()?;
                            let mut cipher = h2c_cipher.take().ok_or(SessionError::PreAuth)?;
                            let shared_peer = Arc::new(Mutex::new(peer));
                            sender_peer = Some(Arc::clone(&shared_peer));
                            let mut pixel_width = stream_dims.0;
                            let mut pixel_height = stream_dims.1;
                            let (stx, srx) = mpsc::channel();
                            stop_sender_tx = Some(stx);
                            let (stx2, srx2) = mpsc::channel();
                            swap_tx = Some(stx2);
                            let media_status_tx = media_status_tx.clone();
                            let cursor_shape_tx = cursor_shape_tx.clone();
                            let independent_cursor = host_caps.contains(Capabilities::CURSOR_SHAPE)
                                && peer_caps.contains(Capabilities::CURSOR_SHAPE);
                            let audio_allowed = audio_allowed.clone();
                            #[cfg(test)]
                            let media_source = self.media_source.clone();
                            let sender_pipeline = pipeline.clone();
                            let sender_bitrate = active_bitrate;
                            let sender_budget = SenderBudget::for_udp_payload_bytes(
                                self.config.effective_max_udp_payload_bytes(),
                            );
                            let idr_limiter = Arc::clone(&idr_limiter);
                            let transport_bitrate = transport_bitrate.clone();
                            let sender_fps = Arc::clone(&sender_fps);
                            let recovery_enabled = peer_caps.contains(Capabilities::FEC_NACK);
                            let nack_rx = nack_rx.take().expect("single sender");
                            let input_echo = peer_caps
                                .contains(Capabilities::INPUT_ECHO)
                                .then(|| input.applied.clone());
                            let handle = thread::spawn(move || {
                                // Pacing waits are sub-millisecond; hold 1 ms timer resolution
                                // on every pipeline, not only the GPU capture loop.
                                #[cfg(target_os = "windows")]
                                let _timer_res = media_gpu_windows::TimerResolution::new();
                                let mut sender = UdpSender {
                                    input_echo,
                                    audio_source_time_enabled: peer_caps
                                        .contains(Capabilities::AUDIO_SOURCE_TIME),
                                    audio_session_origin: Some(session_origin),
                                    audio_opus_enabled: peer_caps
                                        .contains(Capabilities::AUDIO_OPUS),
                                    budget: sender_budget,
                                    incremental: true,
                                    idr_limiter,
                                    bitrate: sender_bitrate,
                                    send_capacity: rustix::net::sockopt::socket_send_buffer_size(
                                        &udp_socket,
                                    )
                                    .unwrap_or_else(|error| {
                                        warn!(%error, "cannot read sender capacity");
                                        32 * 1024
                                    }),
                                    ..Default::default()
                                };
                                let mut queued_video = std::collections::VecDeque::new();
                                let mut pending_cursor_shape = None;
                                sender.trace = host_trace::enabled().cloned();
                                sender.trace_session =
                                    sender.trace.as_ref().map_or(0, |t| t.time(session_origin));
                                info!(%peer, "Starting UDP sender thread");
                                loop {
                                    let peer = *shared_peer.lock().expect("sender peer poisoned");
                                    sender.bitrate =
                                        transport_bitrate.load(Ordering::Acquire) as u32;
                                    sender.recovery.enabled = recovery_enabled;
                                    // Bound feedback processing too: a concurrent producer
                                    // must not keep try_iter alive and starve audio dispatch.
                                    for nack in nack_rx.try_iter().take(32) {
                                        sender.recovery.enqueue(nack, Instant::now());
                                    }
                                    if let Err(error) = sender.send_retransmit_burst(
                                        &udp_socket,
                                        peer,
                                        &mut cipher,
                                        Instant::now(),
                                    ) {
                                        warn!(%error, "NACK retransmission failed");
                                    }
                                    if let Some(shape) = pending_cursor_shape.take() {
                                        match cursor_shape_tx.try_send(shape) {
                                            Ok(()) => {}
                                            Err(mpsc::TrySendError::Full(shape)) => {
                                                pending_cursor_shape = Some(shape)
                                            }
                                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                                        }
                                    }
                                    while let Ok((r, w, h)) = srx2.try_recv() {
                                        receiver = r;
                                        queued_video.clear();
                                        sender.pending = None;
                                        sender.needs_keyframe = true;
                                        pixel_width = w;
                                        pixel_height = h;
                                    }
                                    if !matches!(srx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                                        info!("UDP sender received stop signal");
                                        break;
                                    }
                                    #[cfg(target_os = "macos")]
                                    {
                                        if !audio_allowed.load(Ordering::SeqCst) {
                                            sender.mac_audio = None;
                                        }
                                        if let Err(error) =
                                            sender.send_mac_audio(&udp_socket, peer, &mut cipher)
                                        {
                                            warn!(%error, "Failed to send macOS audio over UDP");
                                        }
                                    }
                                    for _ in 0..MAX_BURSTS_PER_WAKE {
                                        if !sender.pending.as_ref().is_some_and(|pending| {
                                            Instant::now() >= pending.next_at
                                        }) {
                                            break;
                                        }
                                        if let Err(error) =
                                            sender.send_video_burst(&udp_socket, peer, &mut cipher)
                                        {
                                            warn!(%error, "video burst dropped; recovering reference chain");
                                            queued_video.clear();
                                            sender.invalidate_reference(&sender_pipeline);
                                            break;
                                        }
                                    }
                                    sender.request_recovery(&sender_pipeline, Instant::now());
                                    let wait = sender.pending.as_ref().map_or(
                                        Duration::from_millis(5),
                                        |pending| {
                                            pending
                                                .next_at
                                                .saturating_duration_since(Instant::now())
                                        },
                                    );
                                    let event =
                                        if sender.pending.is_none() && !queued_video.is_empty() {
                                            Ok(MediaEvent::Video(
                                                queued_video.pop_front().expect("queued frame"),
                                            ))
                                        } else {
                                            receiver.recv_timeout(wait)
                                        };
                                    match event {
                                        #[cfg(target_os = "macos")]
                                        Ok(MediaEvent::MacReady(wakeup)) => {
                                            wakeup.notify();
                                            sender.mac_wakeup = Some(wakeup);
                                        }

                                        Ok(MediaEvent::Video(frame)) => {
                                            #[cfg(target_os = "macos")]
                                            {
                                                if let Some(wakeup) = &sender.mac_wakeup {
                                                    wakeup.notify();
                                                }
                                                if !audio_allowed.load(Ordering::SeqCst) {
                                                    sender.mac_audio = None;
                                                }
                                            }

                                            if sender.pending.is_some() {
                                                if queued_video.len()
                                                    >= queued_video_limit(
                                                        sender_fps.load(Ordering::Acquire),
                                                    )
                                                {
                                                    queued_video.clear();
                                                    sender.invalidate_reference(&sender_pipeline);
                                                } else {
                                                    queued_video.push_back(frame);
                                                    continue;
                                                }
                                            }
                                            if video_expired(&frame, Instant::now()) {
                                                sender.invalidate_reference(&sender_pipeline);
                                                continue;
                                            }
                                            if sender.needs_keyframe && !frame.is_key_frame {
                                                continue;
                                            }
                                            sender.idle_since = sender_pipeline
                                                .lock()
                                                .expect("pipeline slot poisoned")
                                                .as_ref()
                                                .and_then(|media| media.idle_since());
                                            let size = frame.data.len();
                                            let is_key = frame.is_key_frame;
                                            if let Err(err) = sender.send_frame(
                                                &udp_socket,
                                                peer,
                                                &mut cipher,
                                                pixel_width,
                                                pixel_height,
                                                frame,
                                                session_origin,
                                            ) {
                                                warn!(%err, "Failed to send video frame over UDP");
                                                sender.invalidate_reference(&sender_pipeline);
                                            } else {
                                                debug!(size, is_key, %peer, "Video frame admitted to deadline scheduler");
                                            }
                                        }
                                        #[cfg(target_os = "macos")]
                                        Ok(MediaEvent::MacAudio(slot)) => {
                                            if audio_allowed.load(Ordering::SeqCst) {
                                                sender.mac_audio = Some(slot);
                                                if let Err(error) = sender.send_mac_audio(
                                                    &udp_socket,
                                                    peer,
                                                    &mut cipher,
                                                ) {
                                                    warn!(%error, "Failed to send macOS audio over UDP");
                                                }
                                            } else {
                                                sender.mac_audio = None;
                                                slot.take(Instant::now());
                                            }
                                        }
                                        #[cfg(target_os = "windows")]
                                        Ok(MediaEvent::TimedAudio { pcm, captured_at }) => {
                                            if !audio_allowed.load(Ordering::SeqCst) {
                                                continue;
                                            }
                                            sender.audio_capture_at = Some(captured_at);
                                            if let Err(error) = sender.send_audio(
                                                &udp_socket,
                                                peer,
                                                &mut cipher,
                                                &pcm,
                                            ) {
                                                warn!(%error, "audio datagram send failed");
                                            }
                                        }
                                        Ok(MediaEvent::Audio(bytes)) => {
                                            if !audio_allowed.load(Ordering::SeqCst) {
                                                continue;
                                            }
                                            if let Err(error) = sender.send_audio(
                                                &udp_socket,
                                                peer,
                                                &mut cipher,
                                                &bytes,
                                            ) {
                                                warn!(%error, "audio datagram send failed");
                                            }
                                        }
                                        #[cfg(target_os = "linux")]
                                        Ok(MediaEvent::NativeAudio(slot)) => {
                                            if !audio_allowed.load(Ordering::SeqCst) {
                                                continue;
                                            }
                                            if let Some(block) = slot.take_fresh(Instant::now()) {
                                                sender.audio_capture_at = Some(block.captured_at);
                                                if let Err(error) = sender.send_audio(
                                                    &udp_socket,
                                                    peer,
                                                    &mut cipher,
                                                    &block.pcm,
                                                ) {
                                                    warn!(%error, "Failed to send native audio over UDP");
                                                }
                                            }
                                        }
                                        Ok(MediaEvent::Cursor(cursor, shape_id, shape)) => {
                                            #[cfg(target_os = "macos")]
                                            if let Some(wakeup) = &sender.mac_wakeup {
                                                wakeup.notify();
                                            }
                                            if independent_cursor {
                                                if let Some(shape) = shape {
                                                    pending_cursor_shape = Some(shape);
                                                    match cursor_shape_tx.try_send(
                                                        pending_cursor_shape
                                                            .take()
                                                            .expect("pending shape"),
                                                    ) {
                                                        Ok(()) => {}
                                                        Err(mpsc::TrySendError::Full(shape)) => {
                                                            pending_cursor_shape = Some(shape)
                                                        }
                                                        Err(mpsc::TrySendError::Disconnected(
                                                            _,
                                                        )) => break,
                                                    }
                                                }
                                            }
                                            let _ = sender.send_cursor(
                                                &udp_socket,
                                                peer,
                                                &mut cipher,
                                                &cursor,
                                                independent_cursor.then_some(shape_id.unwrap_or(0)),
                                            );
                                        }
                                        Ok(MediaEvent::Error(err)) => {
                                            // The replaced pipeline may report its own stop as
                                            // an error; switch to the new one instead of ending.
                                            if let Ok((r, w, h)) = srx2.try_recv() {
                                                warn!(%err, "replaced media pipeline reported an error");
                                                receiver = r;
                                                pixel_width = w;
                                                pixel_height = h;
                                                continue;
                                            }
                                            warn!(%err, "Media event error in sender thread");
                                            let _ = media_status_tx.try_send(Some(err));
                                            // Teardown drops swap_tx, waking this receive;
                                            // hotplug recovery supplies the replacement.
                                            match srx2.recv() {
                                                Ok((r, w, h)) => {
                                                    receiver = r;
                                                    pixel_width = w;
                                                    pixel_height = h;
                                                }
                                                Err(_) => break,
                                            }
                                        }
                                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                                            // A restart hands over the new receiver before it
                                            // stops the old pipeline, so a pending swap means
                                            // this disconnect is the replaced pipeline ending.
                                            if let Ok((r, w, h)) = srx2.try_recv() {
                                                receiver = r;
                                                pixel_width = w;
                                                pixel_height = h;
                                                continue;
                                            }
                                            warn!("Media receiver disconnected, exiting sender thread");
                                            let _ = media_status_tx.try_send(None);
                                            match srx2.recv() {
                                                Ok((r, w, h)) => {
                                                    receiver = r;
                                                    pixel_width = w;
                                                    pixel_height = h;
                                                }
                                                Err(_) => break,
                                            }
                                        }
                                    }
                                }
                                drop(receiver);
                                #[cfg(test)]
                                media_source.sender_exited();
                            });
                            sender_thread = Some(handle);
                        }
                    }
                    let now = Instant::now();
                    while let Ok(shape) = cursor_shape_rx.try_recv() {
                        if host_caps.contains(Capabilities::CURSOR_SHAPE)
                            && peer_caps.contains(Capabilities::CURSOR_SHAPE)
                        {
                            send_tcp_control(&mut stream, ControlMessage::CursorShape(shape))?;
                        }
                    }
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    if clipboard_sync
                        && effective_permissions.clipboard
                        && peer_caps.contains(Capabilities::CLIPBOARD_IMAGE)
                        && host_caps.contains(Capabilities::CLIPBOARD_IMAGE)
                        && clipboard_schedule.take_image_due(now, Duration::from_millis(500))
                    {
                        #[cfg(target_os = "linux")]
                        probes.request_clipboard_image()?;
                        #[cfg(not(target_os = "linux"))]
                        if let Some(clipboard) = clipboard.as_mut() {
                            report_clipboard_image(
                                &mut stream,
                                &mut image_id,
                                clipboard.poll_image(),
                            )?;
                        }
                    }
                    if peer_has_stream_options
                        && !peer_caps.contains(Capabilities::GUEST_PERMISSIONS)
                    {
                        let current_policy = HostPolicy {
                            allow_input: effective_permissions.keyboard
                                && effective_permissions.mouse,
                            allow_clipboard: effective_permissions.clipboard,
                        };
                        if current_policy != last_sent_policy {
                            if let Err(error) = send_tcp_control(
                                &mut stream,
                                ControlMessage::HostPolicy(current_policy),
                            ) {
                                warn!(%error, "failed to send updated host policy");
                            } else {
                                last_sent_policy = current_policy;
                            }
                        }
                    }
                    if now >= next_ping {
                        send_tcp_control(&mut stream, ControlMessage::Ping)?;
                        next_ping = now + HEARTBEAT_INTERVAL;
                    }
                    if now.duration_since(last_pong) >= HEARTBEAT_TIMEOUT {
                        warn!(peer = %tcp_peer, "heartbeat timeout");
                        break;
                    }
                    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                    if clipboard_sync && effective_permissions.clipboard {
                        // Linux reads the pasteboard through a subprocess and
                        // macOS through an IPC round trip to pboard, so both are
                        // gated to the protocol's 500 ms cadence (shortened to
                        // 60ms / 180ms after a remote copy/cut shortcut); the
                        // Win32 poll is a single syscall and runs every iteration.
                        #[cfg(target_os = "linux")]
                        let clipboard_due = clipboard_schedule
                            .take_text_due(now, crate::clipboard_linux::DEFAULT_POLL_INTERVAL);
                        #[cfg(target_os = "macos")]
                        let clipboard_due = clipboard_schedule
                            .take_text_due(now, crate::clipboard_macos::POLL_INTERVAL);
                        #[cfg(target_os = "windows")]
                        let clipboard_due = true;
                        if clipboard_due {
                            #[cfg(target_os = "linux")]
                            probes.request_clipboard_text()?;
                            #[cfg(not(target_os = "linux"))]
                            if let Some(clipboard) = clipboard.as_mut() {
                                report_clipboard_text(
                                    &mut stream,
                                    clipboard.poll(),
                                    peer_caps,
                                    host_caps,
                                    &mut text_transfer_id,
                                )?;
                            }
                        }
                    }
                }

                let Some(packet) = packet else {
                    continue;
                };
                let (header, payload) = split_packet(&packet)?;
                if !state.allows(header.packet_type) {
                    debug!(?state, ?header.packet_type, "refusing packet for current state");
                    if state == SessionState::Authenticated
                        && header.packet_type == PacketType::Handshake
                    {
                        return Err(SessionError::AlreadyAuthenticated);
                    }
                    continue;
                }

                match header.packet_type {
                    PacketType::PairingRequest => {
                        if negotiated_identity != BOOTSTRAP_IDENTITY || !self.is_pairing_active() {
                            send_pairing_reject(&mut stream, PairingRejectReason::PairingDisabled)?;
                            continue;
                        }
                        let request = PairingRequest::decode(payload)?;
                        let (response_tx, response_rx) = mpsc::sync_channel(1);
                        let request_id = Uuid::new_v4().to_string();
                        self.guests.request(
                            PendingRequest {
                                id: request_id.clone(),
                                name: request.name.clone(),
                                expires_at: admission_deadline.min(
                                    self.pairing_deadline.ok_or(SessionError::ConsentTimeout)?,
                                ),
                            },
                            response_tx.clone(),
                        );
                        if let Some(consent_sender) = &self.config.consent_sender {
                            consent_sender
                                .send(ConsentPrompt {
                                    client_name: request.name.clone(),
                                    response: response_tx,
                                })
                                .map_err(|_| {
                                    self.guests.finish_request(&request_id);
                                    SessionError::ConsentUnavailable
                                })?;
                        }
                        let approval = response_rx.recv_timeout(
                            admission_deadline
                                .min(self.pairing_deadline.ok_or(SessionError::ConsentTimeout)?)
                                .saturating_duration_since(Instant::now()),
                        );
                        self.guests.finish_request(&request_id);
                        let approved = approval.map_err(|_| SessionError::ConsentTimeout)?;
                        if Instant::now() >= admission_deadline || !self.is_pairing_active() {
                            return Err(SessionError::ConsentTimeout);
                        }
                        let Some(trust) = approved else {
                            send_pairing_reject(&mut stream, PairingRejectReason::DeniedByHost)?;
                            break;
                        };
                        trust.encode()?;
                        if trust != PairingTrust::GuestOnce
                            && !guests::valid_trust(trust, unix_ms_u64())
                        {
                            return Err(SessionError::ConsentTimeout);
                        }
                        session_trust = trust;
                        let record = PairingRecord {
                            id: Uuid::new_v4().to_string().to_uppercase(),
                            name: request.name,
                            key: random_key(),
                            added_at_unix_ms: unix_ms_u64(),
                        };
                        let grant = PairingGrant {
                            pairing_id: record.id.clone(),
                            host_name: self.config.host_name.clone(),
                            key: record.key,
                        };
                        send_tcp_packet(&mut stream, PacketType::PairingGrant, &grant.encode()?)?;
                        granted_pairing_id = Some(record.id.clone());
                        provisional = Some(record);
                        state = SessionState::PairingGranted;
                    }
                    PacketType::Handshake => {
                        if state == SessionState::Authenticated {
                            return Err(SessionError::AlreadyAuthenticated);
                        }
                        let handshake = Handshake::decode(payload)?;
                        let fresh = provisional.is_some();
                        let record = if let Some(record) = &provisional {
                            record.clone()
                        } else {
                            self.config
                                .pairing_store
                                .load(&handshake.pairing_id)?
                                .ok_or(SessionError::UnknownPairing)?
                        };
                        if !fresh {
                            let (trust, permissions) =
                                self.config.pairing_store.authorization(&record.id)?;
                            if !guests::valid_trust(trust, unix_ms_u64()) {
                                return Err(SessionError::UnknownPairing);
                            }
                            session_trust = trust;
                            if let Some(permissions) = permissions {
                                grant_permissions = permissions;
                            }
                        }
                        if let Some(identity_pairing_id) =
                            negotiated_identity.strip_prefix(PAIRING_IDENTITY_PREFIX)
                        {
                            if identity_pairing_id != handshake.pairing_id {
                                return Err(SessionError::IdentityMismatch);
                            }
                        } else if negotiated_identity == BOOTSTRAP_IDENTITY {
                            let Some(expected_id) = &granted_pairing_id else {
                                return Err(SessionError::PreAuth);
                            };
                            if *expected_id != handshake.pairing_id {
                                return Err(SessionError::IdentityMismatch);
                            }
                        } else {
                            return Err(SessionError::IdentityMismatch);
                        }
                        if handshake.version != PROTOCOL_VERSION {
                            return Err(SessionError::Codec(
                                ferryx_rd_proto::CodecError::UnsupportedVersion(handshake.version),
                            ));
                        }
                        clipboard_sync = host_caps.contains(Capabilities::TEXT_CLIPBOARD_SYNC)
                            && handshake
                                .capabilities
                                .contains(Capabilities::TEXT_CLIPBOARD_SYNC);
                        // AppKit's first pasteboard call is a slow pboard round
                        // trip; open it only for an authenticated peer that
                        // negotiated clipboard sync, never inside admission.
                        #[cfg(target_os = "macos")]
                        if clipboard_sync && clipboard.is_none() {
                            clipboard = Some(crate::clipboard_macos::MacClipboard::new());
                        }
                        if !handshake
                            .capabilities
                            .contains(Capabilities::AUTHENTICATED_UDP_REGISTRATION)
                        {
                            return Err(SessionError::MissingAuthenticatedRegistration);
                        }
                        debug!(
                            clipboard_sync,
                            bits = handshake.capabilities.bits(),
                            "capabilities negotiated"
                        );
                        c2h_cipher = Some(DatagramCipher::derive(
                            &record.key,
                            &handshake.session_salt,
                            Direction::ClientToHost,
                        )?);
                        h2c_cipher = Some(DatagramCipher::derive(
                            &record.key,
                            &handshake.session_salt,
                            Direction::HostToClient,
                        )?);
                        peer_caps = handshake.capabilities;
                        #[cfg(target_os = "macos")]
                        {
                            mac_recovery.peer_capabilities = peer_caps;
                        }
                        stream
                            .ssl_stream()
                            .get_ref()
                            .set_write_timeout(Some(Duration::from_secs(5)))?;
                        peer_has_stream_options = handshake
                            .capabilities
                            .contains(Capabilities::STREAM_OPTIONS);
                        let ack = Handshake {
                            name: self.config.host_name.clone(),
                            width: self.config.display.logical_width.min(u16::MAX as u32) as u16,
                            height: self.config.display.logical_height.min(u16::MAX as u32) as u16,
                            scale: self.config.display.scale_factor(),
                            version: PROTOCOL_VERSION,
                            capabilities: Capabilities::STREAM_CONFIGURATION
                                | Capabilities::AUTHENTICATED_UDP_REGISTRATION
                                | Capabilities::STREAM_OPTIONS
                                | host_caps,
                            pairing_id: String::new(),
                            session_salt: [0_u8; 16],
                        };
                        if !peer_caps.contains(Capabilities::PAIRING_TRUST) {
                            let (media_tx, media_rx) =
                                mpsc::sync_channel(SESSION_MEDIA_QUEUE_DEPTH);
                            let started = self
                                .media_source
                                .start_with_capabilities(media_tx, peer_caps)?;
                            active_codec = started.codec();
                            sleep_guard = Some(crate::sleep_inhibit::StreamingGuard::acquire());
                            *pipeline.lock().expect("pipeline slot poisoned") = Some(started);
                            media_receiver = Some(media_rx);
                        }
                        send_tcp_packet(&mut stream, PacketType::HandshakeAck, &ack.encode()?)?;
                        if peer_caps.contains(Capabilities::PAIRING_TRUST) {
                            if fresh {
                                let packet = stream
                                    .read_frame_until(admission_deadline)?
                                    .ok_or(SessionError::ConsentTimeout)?;
                                let (header, payload) = split_packet(&packet)?;
                                if header.packet_type != PacketType::Control
                                    || !matches!(
                                        ControlMessage::decode(payload)?,
                                        ControlMessage::PairingTrustRequest(_)
                                    )
                                {
                                    return Err(SessionError::PreAuth);
                                }
                            }
                            send_tcp_control(
                                &mut stream,
                                ControlMessage::PairingTrustGrant(PairingTrustGrant {
                                    trust: session_trust,
                                }),
                            )?;
                        }
                        if fresh && session_trust != PairingTrust::GuestOnce {
                            if !guests::valid_trust(session_trust, unix_ms_u64()) {
                                send_session_end(
                                    &mut stream,
                                    peer_caps,
                                    SessionEndReason::GuestExpired,
                                )?;
                                break;
                            }
                            self.config.pairing_store.set_authorization(
                                &record.id,
                                session_trust,
                                Some(grant_permissions),
                            )?;
                            self.config.pairing_store.save(record.clone())?;
                        }
                        provisional = None;
                        let guest = GuestSession {
                            id: Uuid::new_v4().to_string(),
                            pairing_id: record.id.clone(),
                            name: record.name.clone(),
                            peer: tcp_peer,
                            trust: session_trust,
                            connected_at: Instant::now(),
                        };
                        granted_permissions = input.limit(guests::intersect(
                            grant_permissions,
                            self.permission_ceiling(host_caps, clipboard_sync),
                        ));
                        let (guard, commands) = self
                            .guests
                            .join(guest.clone(), guests::may_control(granted_permissions));
                        control = guard.control.clone();
                        guest_guard = Some(guard);
                        guest_commands = Some(commands);
                        effective_permissions =
                            guests::under_control(granted_permissions, &control);
                        send_permissions(
                            &mut stream,
                            peer_caps,
                            announced_permissions(
                                peer_caps,
                                granted_permissions,
                                effective_permissions,
                            ),
                        )?;
                        if peer_caps.contains(Capabilities::CONTROL_OWNERSHIP) {
                            send_tcp_control(
                                &mut stream,
                                ControlMessage::ControlOwnerChanged(control.clone()),
                            )?;
                        }
                        if !input.available && peer_caps.contains(Capabilities::INPUT_STATUS) {
                            send_tcp_control(&mut stream, ControlMessage::InputUnavailable)?;
                        }
                        audio_allowed.store(effective_permissions.audio, Ordering::SeqCst);
                        display_lease = Some(self.display_modes.join());
                        if peer_caps.contains(Capabilities::MIC_UPLINK)
                            && host_caps.contains(Capabilities::MIC_UPLINK)
                        {
                            mic = Some(self.mic_hub.join(guest.name.clone()));
                            // The driver may have come or gone since the last probe.
                            self.mic_hub.start_sink_refresh();
                        }
                        active_guest = Some(guest);
                        state = SessionState::Authenticated;
                        if peer_caps.contains(Capabilities::PAIRING_TRUST) {
                            let (media_tx, media_rx) =
                                mpsc::sync_channel(SESSION_MEDIA_QUEUE_DEPTH);
                            let started = self
                                .media_source
                                .start_with_capabilities(media_tx, peer_caps)?;
                            active_codec = started.codec();
                            sleep_guard = Some(crate::sleep_inhibit::StreamingGuard::acquire());
                            *pipeline.lock().expect("pipeline slot poisoned") = Some(started);
                            media_receiver = Some(media_rx);
                        }
                        if peer_has_stream_options {
                            last_sent_policy = HostPolicy {
                                allow_input: effective_permissions.keyboard
                                    && effective_permissions.mouse,
                                allow_clipboard: effective_permissions.clipboard,
                            };
                            let displays = self.displays();
                            if peer_caps.contains(Capabilities::DISPLAY_MODE) {
                                self.send_display_modes(&mut stream, &displays)?;
                            }
                            send_tcp_control(
                                &mut stream,
                                ControlMessage::HostDisplayList(HostDisplayList { displays }),
                            )?;
                            if active_codec != StreamCodecPreference::Auto {
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::StreamOptionsActive(StreamOptionsActive {
                                        request_id: 0,
                                        width: stream_dims.0,
                                        height: stream_dims.1,
                                        fps: active_fps as u16,
                                        codec: active_codec,
                                        display_index: 0,
                                        bitrate: active_bitrate,
                                    }),
                                )?;
                            }
                        }
                        last_pong = Instant::now();
                        next_ping = Instant::now() + HEARTBEAT_INTERVAL;
                        info!(
                            client = handshake.name,
                            "v3 handshake authenticated; UDP ciphers armed"
                        );
                    }
                    PacketType::MicFrame => {
                        // TCP fallback for viewers without a datagram lane. A
                        // frame from a guest that did not negotiate the uplink,
                        // or a malformed one, is dropped without ending the session.
                        if let (Some(mic), Ok(frame)) =
                            (mic.as_mut(), ferryx_rd_proto::MicFrame::decode(payload))
                        {
                            mic.push(frame, Instant::now());
                        }
                    }
                    PacketType::InputBatch => {
                        if !peer_caps.contains(Capabilities::UDP_INPUT) {
                            return Err(SessionError::PreAuth);
                        }
                        let batch = ferryx_rd_proto::InputBatch::decode(payload)?;
                        let mut events = Vec::new();
                        for mut event in input_order.accept(&batch, true) {
                            if !effective_permissions.mouse {
                                continue;
                            }
                            if !effective_permissions.keyboard {
                                event.modifiers = ferryx_rd_proto::Modifiers::empty();
                            }
                            events.push(event);
                        }
                        if peer_caps.contains(Capabilities::INPUT_ECHO) {
                            input.inject_batch(header.sequence, batch.sequence, events)?;
                        } else {
                            for event in events {
                                input.inject(header.sequence, event)?;
                            }
                        }
                    }
                    PacketType::InputEvent => {
                        if state != SessionState::Authenticated {
                            continue;
                        }
                        let mut echo_sequence = None;
                        let mut echo_events = Vec::new();
                        let mut event = if peer_caps.contains(Capabilities::UDP_INPUT) {
                            if payload.len() < InputEvent::SIZE {
                                return Err(SessionError::PreAuth);
                            }
                            let event = InputEvent::decode(&payload[..InputEvent::SIZE])?;
                            let batch =
                                ferryx_rd_proto::InputBatch::decode(&payload[InputEvent::SIZE..])?;
                            echo_sequence = Some(batch.sequence);
                            let mut motions = Vec::new();
                            for mut motion in input_order.accept(&batch, true) {
                                if !effective_permissions.mouse {
                                    continue;
                                }
                                if !effective_permissions.keyboard {
                                    motion.modifiers = ferryx_rd_proto::Modifiers::empty();
                                }
                                motions.push(motion);
                            }
                            if peer_caps.contains(Capabilities::INPUT_ECHO) {
                                echo_events = motions;
                            } else {
                                for motion in motions {
                                    input.inject(header.sequence, motion)?;
                                }
                            }
                            event
                        } else {
                            InputEvent::decode(payload)?
                        };
                        if !effective_permissions.keyboard {
                            event.modifiers = ferryx_rd_proto::Modifiers::empty();
                        }
                        let gamepad = matches!(
                            event.event_type,
                            ferryx_rd_proto::InputEventType::GamepadAxis
                                | ferryx_rd_proto::InputEventType::GamepadButtonDown
                                | ferryx_rd_proto::InputEventType::GamepadButtonUp
                        );
                        if !guests::allows(effective_permissions, event.event_type)
                            || (gamepad && !peer_caps.contains(Capabilities::GAMEPAD))
                        {
                            if !input_disabled_warned {
                                input_disabled_warned = true;
                                warn!("input disabled by host policy");
                                crate::host_log("input disabled by host policy");
                            }
                            let ack = InputAckMessage {
                                sequence: header.sequence,
                                success: false,
                                error_code: 2,
                            };
                            if let Err(error) =
                                send_tcp_control(&mut stream, ControlMessage::InputAck(ack))
                            {
                                warn!(%error, "failed to send input ACK");
                            }
                            if !echo_events.is_empty() {
                                // Apply permitted motion, but never echo the rejected discrete input.
                                for motion in echo_events {
                                    input.inject(header.sequence, motion)?;
                                }
                            }
                            continue;
                        }
                        #[cfg(any(
                            target_os = "windows",
                            target_os = "linux",
                            target_os = "macos"
                        ))]
                        if is_copy_or_cut_keystroke(&event) {
                            clipboard_schedule.schedule_fast_polls(Instant::now());
                        }
                        if peer_caps.contains(Capabilities::INPUT_ECHO) {
                            if let Some(sequence) = echo_sequence {
                                echo_events.push(event);
                                input.inject_batch(header.sequence, sequence, echo_events)?;
                            } else {
                                input.inject(header.sequence, event)?;
                            }
                        } else {
                            input.inject(header.sequence, event)?;
                        }
                    }
                    PacketType::Control => {
                        if state != SessionState::Authenticated {
                            continue;
                        }
                        let control = match early_control.take() {
                            Some(control) => control,
                            None => ControlMessage::decode(payload)?,
                        };
                        if !control.message_type().supported_by(
                            host_caps
                                | Capabilities::STREAM_OPTIONS
                                | Capabilities::STREAM_CONFIGURATION,
                            peer_caps,
                        ) {
                            return Err(SessionError::PreAuth);
                        }
                        match control {
                            ControlMessage::ClockPing(mut probe) => {
                                probe.host_receive_us =
                                    monotonic_us(session_origin, Instant::now());
                                probe.host_send_us = monotonic_us(session_origin, Instant::now());
                                send_tcp_control(&mut stream, ControlMessage::ClockPong(probe))?
                            }
                            ControlMessage::RttPing(probe) => {
                                send_tcp_control(&mut stream, ControlMessage::RttPong(probe))?
                            }
                            ControlMessage::MicState(request) => mic_enabled = request.enabled,
                            ControlMessage::DirectPathOffer(offer) => {
                                // Starts resolving the STUN servers before the answer needs them.
                                let _ = ferryx_rd_net::direct_path::stun_servers_nonblocking();
                                if let Some(refused) = direct_path.offer(
                                    offer,
                                    &self.udp_socket,
                                    Instant::now(),
                                    direct_path::echo_negotiated(host_caps, peer_caps),
                                ) {
                                    send_tcp_control(
                                        &mut stream,
                                        ControlMessage::DirectPathCandidates(refused),
                                    )?
                                }
                            }
                            ControlMessage::DirectPathSwitch(DirectPathSwitch {
                                token,
                                direct: true,
                                candidate_index,
                            }) => match direct_path.chosen(token, candidate_index) {
                                Some(direct) => self.switch_to_direct_path(
                                    &mut stream,
                                    &mut direct_path,
                                    &mut udp_peer,
                                    sender_peer.as_ref(),
                                    (direct, candidate_index),
                                )?,
                                None => debug!(
                                    candidate_index,
                                    "ignoring a direct path choice for an unprobed candidate"
                                ),
                            },
                            ControlMessage::DirectPathSwitch(DirectPathSwitch {
                                token,
                                direct: false,
                                ..
                            }) => {
                                if let Some(tunnel) = direct_path.revert(token) {
                                    if let Some(direct) = udp_peer.replace(tunnel) {
                                        self.udp_recovery
                                            .lock()
                                            .expect("UDP recovery routes poisoned")
                                            .remove(direct);
                                    }
                                    if let Some(shared) = &sender_peer {
                                        *shared.lock().expect("sender peer poisoned") = tunnel;
                                    }
                                    warn!(%tunnel, "client found no direct UDP path; media back on the tunnel");
                                }
                            }
                            ControlMessage::SecureAttentionRequest(request) => {
                                let guest = active_guest.as_ref().ok_or(SessionError::PreAuth)?;
                                // A view-only session must not reach the secure desktop either.
                                let result = if input.available
                                    && guests::may_control(effective_permissions)
                                {
                                    self.guests.secure_attention(guest)
                                } else {
                                    ferryx_rd_proto::SecureAttentionResult::PermissionDenied
                                };
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::SecureAttentionResponse(
                                        SecureAttentionResponse {
                                            request_id: request.request_id,
                                            result,
                                        },
                                    ),
                                )?;
                            }
                            ControlMessage::PairingTrustRequest(_)
                            | ControlMessage::PairingTrustGrant(_)
                            | ControlMessage::GuestPermissions(_)
                            | ControlMessage::HostStatus(_)
                            | ControlMessage::SessionEnded(_)
                            | ControlMessage::ClockPong(_)
                            | ControlMessage::RttPong(_)
                            | ControlMessage::CursorShape(_)
                            | ControlMessage::SecureAttentionResponse(_)
                            | ControlMessage::DisplayModeList(_)
                            | ControlMessage::DisplayModeResult(_)
                            | ControlMessage::MicStatus(_)
                            | ControlMessage::MicStats(_)
                            | ControlMessage::InputUnavailable
                            | ControlMessage::TakeControlResponse(_)
                            | ControlMessage::ReleaseControlResponse(_)
                            | ControlMessage::ControlOwnerChanged(_)
                            | ControlMessage::StreamState(_) => return Err(SessionError::PreAuth),
                            ControlMessage::TakeControlRequest(_)
                            | ControlMessage::ReleaseControlRequest(_)
                                if !peer_caps.contains(Capabilities::CONTROL_OWNERSHIP) =>
                            {
                                return Err(SessionError::PreAuth);
                            }
                            ControlMessage::TakeControlRequest(_) => {
                                let guest = active_guest.as_ref().ok_or(SessionError::PreAuth)?;
                                let response = self.guests.take_control(&guest.id);
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::TakeControlResponse(response),
                                )?;
                            }
                            ControlMessage::ReleaseControlRequest(_) => {
                                let guest = active_guest.as_ref().ok_or(SessionError::PreAuth)?;
                                let response = self.guests.release_control(&guest.id);
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::ReleaseControlResponse(response),
                                )?;
                            }
                            ControlMessage::DisplayModeRequest(request) => {
                                let displays = self.displays();
                                let outcome = if !(effective_permissions.keyboard
                                    && effective_permissions.mouse)
                                {
                                    Err((
                                        DisplayModeStatus::PermissionDenied,
                                        "this device may not control the host".to_owned(),
                                    ))
                                } else if let Some(display) =
                                    displays.iter().find(|d| d.index == request.display_index)
                                {
                                    self.display_modes
                                        .change(&display.name, &request.mode)
                                        .map_err(|error| (error.status(), error.to_string()))
                                } else {
                                    Err((
                                        DisplayModeStatus::InvalidRequest,
                                        format!("unknown display {}", request.display_index),
                                    ))
                                };
                                let (status, message) = match outcome {
                                    Ok(()) => (DisplayModeStatus::Applied, String::new()),
                                    Err((status, message)) => {
                                        warn!(%message, ?status, "display mode request refused");
                                        (status, message)
                                    }
                                };
                                send_tcp_control(
                                    &mut stream,
                                    ControlMessage::DisplayModeResult(DisplayModeResult {
                                        request_id: request.request_id,
                                        status,
                                        message: truncate_str_to_bytes(
                                            &message,
                                            MAX_DISPLAY_MODE_MESSAGE_BYTES,
                                        )
                                        .to_owned(),
                                    }),
                                )?;
                                self.send_display_modes(&mut stream, &self.displays())?;
                                // Pick the new size up now instead of at the next 2 s tick.
                                topology_check = Instant::now();
                                // A probe already in flight may predate the mode change.
                                #[cfg(any(target_os = "linux", target_os = "windows"))]
                                probes.discard_displays();
                            }
                            ControlMessage::ClipboardImageChunk(chunk) => {
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                text_assembly.cancel();
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                if clipboard_sync
                                    && effective_permissions.clipboard
                                    && peer_caps.contains(Capabilities::CLIPBOARD_IMAGE)
                                    && host_caps.contains(Capabilities::CLIPBOARD_IMAGE)
                                {
                                    match image_assembly.push(chunk, Instant::now()) {
                                        Ok(Some(bytes)) => {
                                            #[cfg(target_os = "linux")]
                                            probes.apply_clipboard_image(bytes)?;
                                            #[cfg(not(target_os = "linux"))]
                                            if let Some(clipboard) = clipboard.as_mut() {
                                                if let Err(error) =
                                                    clipboard.apply_remote_image(&bytes)
                                                {
                                                    warn!(%error, "remote image clipboard failed");
                                                }
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(error) => {
                                            warn!(%error, "clipboard image transfer rejected")
                                        }
                                    }
                                } else {
                                    image_assembly.cancel();
                                }
                                #[cfg(not(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                )))]
                                let _ = chunk;
                            }
                            ControlMessage::ClipboardTextChunk(chunk) => {
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                image_assembly.cancel();
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                if clipboard_sync
                                    && effective_permissions.clipboard
                                    && peer_caps.contains(Capabilities::CLIPBOARD_TEXT_CHUNK)
                                    && host_caps.contains(Capabilities::CLIPBOARD_TEXT_CHUNK)
                                {
                                    match text_assembly.push(chunk, Instant::now()) {
                                        Ok(Some(text)) => {
                                            #[cfg(target_os = "linux")]
                                            probes.apply_clipboard_text(text)?;
                                            #[cfg(not(target_os = "linux"))]
                                            if let Some(clipboard) = clipboard.as_mut() {
                                                if let Err(error) =
                                                    clipboard.apply_remote_text(&text)
                                                {
                                                    warn!(%error, "failed to apply chunked remote clipboard text");
                                                }
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(error) => {
                                            warn!(%error, "clipboard text chunk transfer rejected")
                                        }
                                    }
                                } else {
                                    text_assembly.cancel();
                                }
                                #[cfg(not(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                )))]
                                let _ = chunk;
                            }
                            ControlMessage::UnicodeText(msg) => {
                                if !effective_permissions.keyboard {
                                    if !input_disabled_warned {
                                        input_disabled_warned = true;
                                        warn!("input disabled by host policy");
                                        crate::host_log("input disabled by host policy");
                                    }
                                } else {
                                    input.inject_unicode_text(msg.text)?;
                                }
                            }
                            ControlMessage::RequestKeyFrame => {
                                request_forced_idr(&idr_limiter, pipeline, Instant::now())?;
                            }
                            ControlMessage::BitrateAdjust(BitrateAdjust { target_bitrate })
                                if target_bitrate > 0 =>
                            {
                                let slot = pipeline.lock().expect("pipeline slot poisoned");
                                if let Some(media) = slot.as_ref() {
                                    if let Err(error) = media.update_bitrate(target_bitrate as u32)
                                    {
                                        // A rejected quality change must not end the
                                        // session; the stream stays at its old bitrate.
                                        warn!(%error, target_bitrate, "bitrate adjust failed");
                                    } else {
                                        active_bitrate = target_bitrate as u32;
                                        transport_bitrate
                                            .store(u64::from(active_bitrate), Ordering::Release);
                                    }
                                }
                            }
                            ControlMessage::StreamConfigRequest(req) => {
                                let reject_reason = if req.desired.width == 0
                                    || req.desired.height == 0
                                    || req.desired.width > 7680
                                    || req.desired.height > 4320
                                {
                                    Some((
                                        StreamConfigurationErrorCode::UnsupportedDimensions,
                                        "unsupported dimensions",
                                    ))
                                } else if req.desired.frames_per_second == 0
                                    || req.desired.frames_per_second > 240
                                {
                                    Some((
                                        StreamConfigurationErrorCode::UnsupportedFps,
                                        "unsupported fps",
                                    ))
                                } else if req.desired.bitrate < 100_000
                                    || req.desired.bitrate > 300_000_000
                                {
                                    Some((
                                        StreamConfigurationErrorCode::UnsupportedBitrate,
                                        "unsupported bitrate",
                                    ))
                                } else {
                                    None
                                };
                                match reject_reason {
                                    Some((reason, message)) => {
                                        send_tcp_control(
                                            &mut stream,
                                            ControlMessage::StreamConfigReject(
                                                StreamConfigurationReject {
                                                    request_id: req.request_id,
                                                    reason,
                                                    message: message.to_owned(),
                                                },
                                            ),
                                        )?;
                                    }
                                    None => {
                                        // A submission that failed must never be reported
                                        // back to the client as the active configuration.
                                        let applied = {
                                            let slot =
                                                pipeline.lock().expect("pipeline slot poisoned");
                                            match slot.as_ref() {
                                                Some(media) => media
                                                    .update_bitrate(req.desired.bitrate)
                                                    .map(|()| req.desired.bitrate),
                                                None => Ok(active_bitrate),
                                            }
                                        };
                                        match applied {
                                            Ok(bitrate) => {
                                                active_bitrate = bitrate;
                                                transport_bitrate.store(
                                                    u64::from(active_bitrate),
                                                    Ordering::Release,
                                                );
                                                let active = StreamConfiguration {
                                                    width: self.config.display.pixel_width,
                                                    height: self.config.display.pixel_height,
                                                    bitrate: active_bitrate,
                                                    frames_per_second: self.config.frames_per_second
                                                        as u16,
                                                };
                                                send_tcp_control(
                                                    &mut stream,
                                                    ControlMessage::StreamConfigResponse(
                                                        StreamConfigurationResponse {
                                                            request_id: req.request_id,
                                                            active,
                                                        },
                                                    ),
                                                )?;
                                            }
                                            Err(error) => {
                                                warn!(%error, "stream configuration bitrate was not applied");
                                                send_tcp_control(
                                                    &mut stream,
                                                    ControlMessage::StreamConfigReject(
                                                        StreamConfigurationReject {
                                                            request_id: req.request_id,
                                                            reason: StreamConfigurationErrorCode::UnsupportedBitrate,
                                                            message: "bitrate update was not applied"
                                                                .to_owned(),
                                                        },
                                                    ),
                                                )?;
                                            }
                                        }
                                    }
                                }
                            }
                            ControlMessage::StreamOptionsRequest(request) => {
                                let displays = self.displays();
                                match validate_stream_options(&request, &displays) {
                                    Err((reason, message)) => {
                                        send_tcp_control(
                                            &mut stream,
                                            ControlMessage::StreamConfigReject(
                                                StreamConfigurationReject {
                                                    request_id: request.request_id,
                                                    reason,
                                                    message,
                                                },
                                            ),
                                        )?;
                                        continue;
                                    }
                                    Ok(()) => {
                                        // H2b: restart pipeline here
                                        let factory = match &self.restart_factory {
                                            Some(f) => f,
                                            None => {
                                                send_tcp_control(
                                                    &mut stream,
                                                    ControlMessage::StreamConfigReject(
                                                        StreamConfigurationReject {
                                                            request_id: request.request_id,
                                                            reason:
                                                                StreamConfigurationErrorCode::RejectedByPeer,
                                                            message: "stream options are not supported on this host platform yet".to_owned(),
                                                        },
                                                    ),
                                                )?;
                                                continue;
                                            }
                                        };
                                        let selected = &displays[request.display_index as usize];
                                        let native_w = selected.width;
                                        let native_h = selected.height;
                                        let w = (((native_w as u64)
                                            * (request.scale_permille as u64)
                                            / 1000)
                                            & !1)
                                            .max(2)
                                            as u32;
                                        let h = (((native_h as u64)
                                            * (request.scale_permille as u64)
                                            / 1000)
                                            & !1)
                                            .max(2)
                                            as u32;
                                        let resolved_codec = request.codec;
                                        let bitrate = if request.bitrate != 0 {
                                            request.bitrate
                                        } else {
                                            active_bitrate
                                        };
                                        let output_name = displays
                                            .get(request.display_index as usize)
                                            .map(|d| d.name.clone());
                                        let restart = StreamRestart {
                                            width: w,
                                            height: h,
                                            scale_permille: request.scale_permille,
                                            fps: request.fps as u32,
                                            codec: resolved_codec,
                                            output_name,
                                            bitrate,
                                        };
                                        let source = factory(&restart);
                                        #[cfg(target_os = "windows")]
                                        if request.scale_permille != 1000
                                            && !source.supports_cpu_scaling()
                                        {
                                            send_tcp_control(&mut stream, ControlMessage::StreamConfigReject(StreamConfigurationReject {
                                                request_id: request.request_id,
                                                reason: StreamConfigurationErrorCode::UnsupportedDimensions,
                                                message: "Windows CPU capture does not support scaling".into(),
                                            }))?;
                                            continue;
                                        }
                                        let (tx, rx) =
                                            mpsc::sync_channel(SESSION_MEDIA_QUEUE_DEPTH);
                                        let mut rx = Some(rx);
                                        // DXGI grants one desktop duplication per output per
                                        // process. Starting the replacement while the running
                                        // pipeline still holds it makes the GPU path fail, and
                                        // the session silently drops to CPU capture with the
                                        // software encoder. Release the old pipeline first: the
                                        // sender switches to the new receiver before the old one
                                        // ends, and `swap_guard` keeps that receiver connected
                                        // until a pipeline (new or restored) feeds it.
                                        #[cfg(target_os = "windows")]
                                        let swap_guard = tx.clone();
                                        #[cfg(target_os = "windows")]
                                        {
                                            let rx =
                                                rx.take().expect("receiver not yet handed over");
                                            if let Some(ref stx) = swap_tx {
                                                let _ = stx.send((rx, w, h));
                                            } else {
                                                media_receiver = Some(rx);
                                                stream_dims = (w, h);
                                            }
                                            let old_handle = pipeline
                                                .lock()
                                                .expect("pipeline slot poisoned")
                                                .take();
                                            if let Some(mut old) = old_handle {
                                                old.stop();
                                            }
                                        }
                                        let new_handle = match source
                                            .start_with_capabilities(tx, peer_caps)
                                        {
                                            Ok(handle) => handle,
                                            Err(error) => {
                                                warn!(%error, "failed to start restarted media pipeline");
                                                send_tcp_control(
                                                    &mut stream,
                                                    ControlMessage::StreamConfigReject(
                                                        StreamConfigurationReject {
                                                            request_id: request.request_id,
                                                            reason:
                                                                StreamConfigurationErrorCode::RejectedByPeer,
                                                            message: format!("pipeline start error: {error}"),
                                                        },
                                                    ),
                                                )?;
                                                // The old pipeline is already gone: restore the
                                                // active configuration so the session keeps video.
                                                #[cfg(target_os = "windows")]
                                                {
                                                    let display = displays
                                                        .iter()
                                                        .find(|d| {
                                                            Some(&d.name)
                                                                == selected_output.as_ref()
                                                        })
                                                        .unwrap_or(selected);
                                                    let scaled = |side: u32| {
                                                        ((u64::from(side) * u64::from(active_scale)
                                                            / 1000)
                                                            as u32
                                                            & !1)
                                                            .max(2)
                                                    };
                                                    let previous = StreamRestart {
                                                        width: scaled(display.width),
                                                        height: scaled(display.height),
                                                        scale_permille: active_scale,
                                                        fps: active_fps,
                                                        codec: active_codec,
                                                        output_name: Some(display.name.clone()),
                                                        bitrate: active_bitrate,
                                                    };
                                                    let (ptx, prx) = mpsc::sync_channel(
                                                        SESSION_MEDIA_QUEUE_DEPTH,
                                                    );
                                                    if let Some(ref stx) = swap_tx {
                                                        let _ = stx.send((
                                                            prx,
                                                            previous.width,
                                                            previous.height,
                                                        ));
                                                    } else {
                                                        media_receiver = Some(prx);
                                                        stream_dims =
                                                            (previous.width, previous.height);
                                                    }
                                                    let restored = factory(&previous)
                                                        .start_with_capabilities(ptx, peer_caps)?;
                                                    if let Err(error) = restored.force_key_frame() {
                                                        warn!(%error, "failed to force key frame on restored media pipeline");
                                                    }
                                                    *pipeline
                                                        .lock()
                                                        .expect("pipeline slot poisoned") =
                                                        Some(restored);
                                                    drop(swap_guard);
                                                }
                                                continue;
                                            }
                                        };
                                        #[cfg(target_os = "windows")]
                                        drop(swap_guard);
                                        #[cfg(target_os = "macos")]
                                        {
                                            if let Some(mut previous) = pending_mac.take() {
                                                previous.handle.stop();
                                            }
                                            pending_mac = Some(PendingMacPipeline {
                                                handle: new_handle,
                                                receiver: rx
                                                    .take()
                                                    .expect("receiver not yet handed over"),
                                                restart,
                                                response: Some(StreamOptionsActive {
                                                    request_id: request.request_id,
                                                    width: w,
                                                    height: h,
                                                    fps: request.fps,
                                                    codec: resolved_codec,
                                                    display_index: request.display_index,
                                                    bitrate,
                                                }),
                                            });
                                            continue;
                                        }
                                        #[cfg(not(target_os = "macos"))]
                                        {
                                            let resolved_codec = new_handle.codec();
                                            // Hand the receiver over FIRST (Windows already did)
                                            if let Some(rx) = rx.take() {
                                                if let Some(ref stx) = swap_tx {
                                                    let _ = stx.send((rx, w, h));
                                                } else {
                                                    media_receiver = Some(rx);
                                                    stream_dims = (w, h);
                                                }
                                            }
                                            // THEN take old handle and stop it
                                            let old_handle = pipeline
                                                .lock()
                                                .expect("pipeline slot poisoned")
                                                .take();
                                            if let Some(mut old) = old_handle {
                                                old.stop();
                                            }
                                            if let Err(error) = new_handle.force_key_frame() {
                                                warn!(%error, "failed to force key frame on restarted media pipeline");
                                            }
                                            *pipeline.lock().expect("pipeline slot poisoned") =
                                                Some(new_handle);
                                            #[cfg(target_os = "linux")]
                                            if let Some(geometry) = probe_linux_input_geometry(
                                                restart.output_name.as_deref(),
                                            ) {
                                                input.dispatch(move |input| {
                                                    if let Err(error) = input.update_geometry(geometry) {
                                                        warn!(%error, "input geometry update failed");
                                                    }
                                                })?;
                                            }
                                            #[cfg(target_os = "macos")]
                                            if let Some(info) = restart
                                                .output_name
                                                .as_deref()
                                                .and_then(|id| id.parse().ok())
                                                .and_then(|id| {
                                                    ScreenCapture::display_info_for(id).ok()
                                                })
                                            {
                                                input.dispatch(move |input| {
                                                    reset_input(input);
                                                    *input = InputInjector::with_origin(
                                                        info.logical_width as f32,
                                                        info.logical_height as f32,
                                                        info.desktop_x as f32,
                                                        info.desktop_y as f32,
                                                    );
                                                })?;
                                            }
                                            active_bitrate = bitrate;
                                            transport_bitrate.store(
                                                u64::from(active_bitrate),
                                                Ordering::Release,
                                            );
                                            selected_output = restart.output_name.clone();
                                            active_scale = request.scale_permille;
                                            active_fps = request.fps as u32;
                                            sender_fps.store(active_fps, Ordering::Release);
                                            active_codec = resolved_codec;
                                            #[cfg(target_os = "windows")]
                                            if let Some(target) = source.output_target() {
                                                input.dispatch(move |input| {
                                                    input.update_target(target);
                                                    if let Err(error) = input.refresh_virtual_desktop() {
                                                        warn!(%error, "input desktop refresh failed");
                                                    }
                                                })?;
                                            }
                                            send_tcp_control(
                                                &mut stream,
                                                ControlMessage::StreamOptionsActive(
                                                    StreamOptionsActive {
                                                        request_id: request.request_id,
                                                        width: w,
                                                        height: h,
                                                        fps: request.fps,
                                                        codec: resolved_codec,
                                                        display_index: request.display_index,
                                                        bitrate,
                                                    },
                                                ),
                                            )?;
                                            crate::host_log(&format!(
                                            "stream options applied: {w}x{h} fps={} codec={:?} display={}",
                                            request.fps, resolved_codec, request.display_index
                                        ));
                                        }
                                    }
                                }
                            }
                            ControlMessage::Ping => {
                                send_tcp_control(&mut stream, ControlMessage::Pong)?;
                            }
                            ControlMessage::Pong => last_pong = Instant::now(),
                            ControlMessage::ClipboardSyncRequest(request) => {
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                if clipboard_sync
                                    && effective_permissions.clipboard
                                    && matches!(
                                        request.direction,
                                        ClipboardSyncDirection::HostToClient
                                            | ClipboardSyncDirection::Bidirectional
                                    )
                                {
                                    #[cfg(target_os = "linux")]
                                    probes.request_clipboard_text()?;
                                    #[cfg(not(target_os = "linux"))]
                                    if let Some(clipboard) = clipboard.as_ref() {
                                        report_clipboard_text(
                                            &mut stream,
                                            clipboard.read_snapshot(),
                                            peer_caps,
                                            host_caps,
                                            &mut text_transfer_id,
                                        )?;
                                    }
                                }
                                #[cfg(not(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                )))]
                                let _ = request;
                            }
                            ControlMessage::ClipboardSyncUpdate(update) => {
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                {
                                    image_assembly.cancel();
                                    text_assembly.cancel();
                                }
                                #[cfg(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                ))]
                                if clipboard_sync
                                    && effective_permissions.clipboard
                                    && matches!(
                                        update.direction,
                                        ClipboardSyncDirection::ClientToHost
                                            | ClipboardSyncDirection::Bidirectional
                                    )
                                {
                                    #[cfg(target_os = "linux")]
                                    probes.apply_clipboard_text(update.text)?;
                                    #[cfg(not(target_os = "linux"))]
                                    if let Some(clipboard) = clipboard.as_mut() {
                                        if let Err(error) =
                                            clipboard.apply_remote_text(&update.text)
                                        {
                                            warn!(%error, "failed to apply remote clipboard text");
                                        }
                                    }
                                }
                                #[cfg(not(any(
                                    target_os = "windows",
                                    target_os = "linux",
                                    target_os = "macos"
                                )))]
                                let _ = update;
                            }
                            ControlMessage::Disconnect | ControlMessage::StopStream => break,
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }

            Ok(())
        })();

        // Stop the media pipeline before joining its consumer. `media.stop()`
        // releases the producer's event sender, which is how the UDP sender
        // thread observes a closed channel and exits. Joining first could wait
        // forever on a sender that never wakes, and because the pipeline stop
        // used to run last, that wait leaked the capture and encode workers at
        // full CPU for the rest of the daemon's life.
        #[cfg(target_os = "macos")]
        if let Some(mut pending) = pending_mac.take() {
            pending.handle.stop();
        }
        drop(media_receiver);
        audio_allowed.store(false, Ordering::SeqCst);
        if let Some(tx) = stop_sender_tx {
            let _ = tx.send(());
        }
        // Wake a sender awaiting hotplug recovery as well as one consuming media.
        drop(swap_tx);
        if let Some(mut media) = pipeline.lock().expect("pipeline slot poisoned").take() {
            media.stop();
        }
        if let Some(handle) = sender_thread.take() {
            if !join_with_deadline(handle, SENDER_JOIN_TIMEOUT) {
                warn!("UDP sender thread did not exit before the teardown deadline");
            }
        }
        // Closing dispatch drains accepted events in order, then releases held input.
        input.stop();
        state = SessionState::Closed;
        drop(sleep_guard);
        drop(guest_guard);
        // The last session out puts every display it changed back.
        drop(display_lease);
        if let Some(trace) = host_trace::enabled() {
            if let Err(error) = trace.dump() {
                warn!(%error, "Host diagnostic dump failed");
            }
        }
        {
            let mut routes = self
                .udp_recovery
                .lock()
                .expect("UDP recovery routes poisoned");
            for peer in udp_peer.into_iter().chain(direct_path.tunnel()) {
                routes.remove(peer);
            }
        }
        debug!(?state, "session closed");
        result
    }

    /// Reads datagrams from the current offer's client IPs: answers echo requests, and returns
    /// the first authenticated probe whose reply the client can receive: its address with the
    /// host candidate index it names.
    fn discover_direct_path(
        &self,
        direct: &mut direct_path::DirectPathHost,
        cipher: &mut DatagramCipher,
        now: Instant,
    ) -> Result<Option<(SocketAddr, u8)>, SessionError> {
        if !direct.pending(now) {
            return Ok(None);
        }
        let mut routes = self
            .udp_recovery
            .lock()
            .expect("UDP recovery routes poisoned");
        for _ in 0..MAX_UDP_DISCOVERY_BURST {
            let Some((packet, peer)) =
                routes.discovery_from(&self.udp_socket, direct.client_ips())?
            else {
                return Ok(None);
            };
            if packet.len() < ENCRYPTED_DATAGRAM_OVERHEAD {
                continue;
            }
            if let Ok((header, payload)) = cipher.open_datagram(&packet) {
                if let Some(index) = direct.accept_probe(header.packet_type, &payload) {
                    // An unusable one is passed over: the client probes its other candidates.
                    if direct.replies_from_candidate(index, peer) {
                        return Ok(Some((peer, index)));
                    }
                }
                if let Some(reply) = direct.answer_echo(peer, header.packet_type, &payload, now) {
                    direct_path::send_echo_reply(&self.udp_socket, peer, reply);
                }
            }
        }
        Ok(None)
    }

    /// Moves media from the registered tunnel endpoint to `choice` (the client's address and the
    /// host candidate it reached) and reports the switch.
    fn switch_to_direct_path(
        &self,
        stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
        direct_path: &mut direct_path::DirectPathHost,
        udp_peer: &mut Option<SocketAddr>,
        sender_peer: Option<&Arc<Mutex<SocketAddr>>>,
        choice: (SocketAddr, u8),
    ) -> Result<(), SessionError> {
        let (direct, candidate_index) = choice;
        let Some(tunnel) = *udp_peer else {
            debug!("ignoring a direct path choice before the tunnel endpoint registered");
            return Ok(());
        };
        self.udp_recovery
            .lock()
            .expect("UDP recovery routes poisoned")
            .register(direct);
        *udp_peer = Some(direct);
        if let Some(shared) = sender_peer {
            *shared.lock().expect("sender peer poisoned") = direct;
        }
        let token = direct_path.switched(tunnel);
        info!(%tunnel, %direct, candidate_index, "media moved to a direct UDP path");
        send_tcp_control(
            stream,
            ControlMessage::DirectPathSwitch(DirectPathSwitch {
                token,
                direct: true,
                candidate_index,
            }),
        )
    }

    fn discover_udp_peer(
        &self,
        tcp_peer: SocketAddr,
        udp_peer: &mut Option<SocketAddr>,
        receive_cipher: Option<&mut DatagramCipher>,
    ) -> Result<(), SessionError> {
        let Some(cipher) = receive_cipher else {
            return Ok(());
        };
        let mut routes = self
            .udp_recovery
            .lock()
            .expect("UDP recovery routes poisoned");
        for _ in 0..MAX_UDP_DISCOVERY_BURST {
            let Some((packet, peer)) = routes.discovery(&self.udp_socket, tcp_peer.ip())? else {
                return Ok(());
            };
            if udp_peer.is_some() {
                continue;
            }
            if packet.len() < ENCRYPTED_DATAGRAM_OVERHEAD {
                continue;
            }
            if let Ok((header, payload)) = cipher.open_datagram(&packet) {
                if header.packet_type == PacketType::Ping && payload.is_empty() {
                    *udp_peer = Some(peer);
                    routes.register(peer);
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// Maximum number of UDP registration datagrams processed per discovery step
/// before yielding back to the outer session loop to prevent TCP control starvation.
pub const MAX_UDP_DISCOVERY_BURST: usize = 32;

/// Explicit conservative UDP payload budget ensuring datagrams never exceed
/// the 1280-byte MTU standard for IPv6 and Tailscale / WireGuard virtual interfaces.
///
/// Budget calculation:
/// ```text
///   1280 bytes MTU
/// -   40 bytes IPv6 header (or 20 bytes IPv4)
/// -    8 bytes UDP header
/// = 1232 bytes maximum UDP payload under IPv6
/// ```
///
/// To provide safe headroom for IP options and encapsulation headers,
/// MahoRD targets a conservative 1200-byte UDP payload budget by default.
/// [`HostConfig::max_udp_payload_bytes`] overrides it per session (QUIC tunnels
/// use [`QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES`]).
pub const UDP_PAYLOAD_BUDGET: usize = DEFAULT_MAX_UDP_PAYLOAD_BYTES;

/// Encrypted envelope overhead on the wire:
/// PacketHeader::SIZE (12 B) + udp_gcm::NONCE_SIZE (12 B) + udp_gcm::TAG_SIZE (16 B) = 40 bytes.
pub const ENCRYPTED_DATAGRAM_OVERHEAD: usize =
    PacketHeader::SIZE + ferryx_rd_net::udp_gcm::NONCE_SIZE + ferryx_rd_net::udp_gcm::TAG_SIZE;

/// Maximum plaintext payload per datagram within the conservative UDP payload budget:
/// 1200 - 40 = 1160 bytes.
pub const MAX_SENDER_PLAINTEXT_PAYLOAD: usize = UDP_PAYLOAD_BUDGET - ENCRYPTED_DATAGRAM_OVERHEAD;

/// MTU-safe sender video chunk size (1154 bytes).
/// Plaintext video chunk payload = FrameChunk::HEADER_SIZE (6 B) + data bytes.
/// Total datagram = 40 (envelope) + 6 (header) + 1154 (data) = 1200 bytes <= UDP_PAYLOAD_BUDGET.
/// Note: Wire protocol accepts up to MAX_VIDEO_CHUNK_BYTES (1382 B) on the receiver side.
pub const SENDER_MAX_VIDEO_CHUNK_BYTES: usize =
    MAX_SENDER_PLAINTEXT_PAYLOAD - ferryx_rd_proto::FrameChunk::HEADER_SIZE;

/// MTU-safe sender audio fragment size (1152 bytes).
/// Plaintext audio fragment payload = AudioFragmentHeader::SIZE (8 B) + data bytes.
/// Total datagram = 40 (envelope) + 8 (header) + 1152 (data) = 1200 bytes <= UDP_PAYLOAD_BUDGET.
/// Note: Wire protocol accepts up to MAX_AUDIO_FRAGMENT_BYTES (1380 B) on the receiver side.
pub const SENDER_MAX_AUDIO_FRAGMENT_BYTES: usize =
    MAX_SENDER_PLAINTEXT_PAYLOAD - AudioFragmentHeader::SIZE;

const _: () = assert!(SENDER_MAX_VIDEO_CHUNK_BYTES <= MAX_VIDEO_CHUNK_BYTES);
const _: () = assert!(SENDER_MAX_AUDIO_FRAGMENT_BYTES <= MAX_AUDIO_FRAGMENT_BYTES);
const _: () = assert!(
    ENCRYPTED_DATAGRAM_OVERHEAD
        + ferryx_rd_proto::FrameChunk::HEADER_SIZE
        + SENDER_MAX_VIDEO_CHUNK_BYTES
        <= UDP_PAYLOAD_BUDGET
);
const _: () = assert!(
    ENCRYPTED_DATAGRAM_OVERHEAD + AudioFragmentHeader::SIZE + SENDER_MAX_AUDIO_FRAGMENT_BYTES
        <= UDP_PAYLOAD_BUDGET
);

/// Per-session MTU-safe sender geometry derived from one UDP payload budget.
///
/// Every emitted media datagram is
/// `ENCRYPTED_DATAGRAM_OVERHEAD + media header + payload`, so capping each
/// payload by `max_plaintext_payload - header` keeps the sealed datagram at or
/// below `max_udp_payload_bytes` for video chunks, FEC parity and audio
/// fragments alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenderBudget {
    /// Clamped datagram budget this geometry was derived from.
    pub max_udp_payload_bytes: usize,
    /// Budget minus the encrypted envelope; the plaintext payload ceiling.
    pub max_plaintext_payload: usize,
    /// `FrameChunk` data bytes per datagram.
    pub video_chunk_bytes: usize,
    /// `FrameParity` data bytes per datagram (its header is wider).
    pub parity_chunk_bytes: usize,
    /// `AudioFragment` data bytes per datagram.
    pub audio_fragment_bytes: usize,
}

impl SenderBudget {
    /// Clamps `budget` into [`MIN_MAX_UDP_PAYLOAD_BYTES`]`..=`[`MAX_MAX_UDP_PAYLOAD_BYTES`]
    /// and derives every media payload size from it. All results are nonzero:
    /// the floor still clears the envelope plus the widest media header.
    pub fn for_udp_payload_bytes(budget: usize) -> Self {
        let clamped_udp_budget = budget.clamp(MIN_MAX_UDP_PAYLOAD_BYTES, MAX_MAX_UDP_PAYLOAD_BYTES);
        let max_plaintext = clamped_udp_budget - ENCRYPTED_DATAGRAM_OVERHEAD;
        Self {
            max_udp_payload_bytes: clamped_udp_budget,
            max_plaintext_payload: max_plaintext,
            video_chunk_bytes: (max_plaintext - ferryx_rd_proto::FrameChunk::HEADER_SIZE)
                .min(MAX_VIDEO_CHUNK_BYTES),
            parity_chunk_bytes: (max_plaintext - ferryx_rd_proto::FrameParity::HEADER_SIZE)
                .min(MAX_VIDEO_CHUNK_BYTES),
            audio_fragment_bytes: (max_plaintext - AudioFragmentHeader::SIZE)
                .min(MAX_AUDIO_FRAGMENT_BYTES),
        }
    }
}

impl Default for SenderBudget {
    fn default() -> Self {
        Self::for_udp_payload_bytes(DEFAULT_MAX_UDP_PAYLOAD_BYTES)
    }
}

// The accepted range must stay inside the wire protocol's own limits.
const _: () = assert!(
    MAX_MAX_UDP_PAYLOAD_BYTES
        - ENCRYPTED_DATAGRAM_OVERHEAD
        - ferryx_rd_proto::FrameParity::HEADER_SIZE
        <= MAX_VIDEO_CHUNK_BYTES
);
const _: () = assert!(
    MAX_MAX_UDP_PAYLOAD_BYTES
        - ENCRYPTED_DATAGRAM_OVERHEAD
        - ferryx_rd_proto::FrameChunk::HEADER_SIZE
        <= MAX_VIDEO_CHUNK_BYTES
);
const _: () = assert!(
    MAX_MAX_UDP_PAYLOAD_BYTES - ENCRYPTED_DATAGRAM_OVERHEAD - AudioFragmentHeader::SIZE
        <= MAX_AUDIO_FRAGMENT_BYTES
);
// The floor must still leave a nonempty payload behind the widest header,
// so no derived chunk size can be zero and no division can be by zero.
const _: () = assert!(
    MIN_MAX_UDP_PAYLOAD_BYTES
        - ENCRYPTED_DATAGRAM_OVERHEAD
        - ferryx_rd_proto::FrameParity::HEADER_SIZE
        > 0
);

const VIDEO_SEND_DEADLINE: Duration = Duration::from_millis(100);
const IDR_RETRY_INTERVAL: Duration = crate::idr::IDR_INTERVAL;

fn request_forced_idr(
    limiter: &crate::idr::ForcedIdrLimiter,
    pipeline: &PipelineSlot,
    now: Instant,
) -> Result<bool, SessionError> {
    limiter.request(now, || {
        let slot = pipeline.lock().expect("pipeline slot poisoned");
        if let Some(media) = slot.as_ref() {
            media.force_key_frame()?;
            Ok(true)
        } else {
            Ok(false)
        }
    })
}

/// Pacing debt a late wakeup may repay at once. Sleeps cannot end sooner than the OS timer
/// period (1 ms on Windows even with `timeBeginPeriod(1)`), while a burst interval at tens of
/// Mbit/s is a fraction of that. Scheduling the next burst from the previous deadline instead of
/// from `now` keeps that lateness as credit, so the sender reaches its configured rate rather
/// than one burst per timer tick; the bound keeps a long stall from turning into a line-rate
/// flood.
const PACING_CREDIT: Duration = Duration::from_millis(2);

/// Most bursts sent back to back in one wakeup while repaying pacing debt, so NACK,
/// cursor and stop handling still run between them.
const MAX_BURSTS_PER_WAKE: usize = 16;

fn paced_next(previous: Instant, now: Instant, interval: Duration) -> Instant {
    let floor = now.checked_sub(PACING_CREDIT).unwrap_or(now);
    previous.max(floor) + interval
}

fn video_expired(frame: &VideoFrame, now: Instant) -> bool {
    // Encoding is outside the sender's control; recovery IDRs must finish.
    !frame.is_key_frame && now >= frame.encode_completed_at + VIDEO_SEND_DEADLINE
}

enum PendingFrameData {
    Owned(Vec<u8>),
    Shared(Arc<Vec<u8>>),
}

impl PendingFrameData {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes.as_slice(),
            Self::Shared(bytes) => bytes.as_slice(),
        }
    }

    fn len(&self) -> usize {
        self.as_slice().len()
    }
}

struct PendingVideo {
    data: PendingFrameData,
    is_key_frame: bool,
    capture_at: Instant,
    encode_started_at: Instant,
    encode_completed_at: Instant,
    index: usize,
    chunk_size: usize,
    parity: VecDeque<ferryx_rd_proto::FrameParity>,
    frame_id: u32,
    session_origin: Instant,
    next_at: Instant,
}

#[derive(Default)]
struct UdpSender {
    input_echo: Option<Arc<Mutex<AppliedInput>>>,
    retransmit_at: Option<Instant>,
    recovery: transport_recovery::Recovery,
    idr_limiter: Arc<crate::idr::ForcedIdrLimiter>,
    pending: Option<PendingVideo>,
    incremental: bool,
    /// [`MediaHandle::idle_since`] as of the frame being sent.
    idle_since: Option<Instant>,
    needs_keyframe: bool,
    last_idr_request: Option<Instant>,
    send_capacity: usize,
    largest_keyframe: usize,
    bitrate: u32,
    /// MTU-safe payload geometry for every datagram this sender emits.
    budget: SenderBudget,
    #[cfg(target_os = "linux")]
    batch: Vec<Vec<u8>>,
    trace: Option<Arc<host_trace::Trace>>,
    trace_session: u64,
    trace_keyframe: bool,
    sequence: u32,
    frame_id: u32,
    audio_frame_id: u32,
    audio_opus_enabled: bool,
    audio_source_time_enabled: bool,
    audio_session_origin: Option<Instant>,
    audio_capture_at: Option<Instant>,
    audio_next_capture_at: Option<Instant>,
    audio_opus: Option<crate::audio_opus::AudioOpusEncoder>,
    audio_opus_payload: Vec<u8>,
    audio_timed_payload: Vec<u8>,
    payload: Vec<u8>,
    datagram: Vec<u8>,
    /// Empty between frames; only its allocation is kept for the FEC slice table.
    fec_chunks: Vec<&'static [u8]>,
    #[cfg(target_os = "macos")]
    mac_audio: Option<Arc<MacAudioSlot>>,
    #[cfg(target_os = "macos")]
    mac_wakeup: Option<Arc<crate::capture_macos::Wakeup>>,
}

impl UdpSender {
    fn send_retransmit_burst(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        now: Instant,
    ) -> Result<(), SessionError> {
        if self.retransmit_at.is_some_and(|at| now < at) {
            return Ok(());
        }
        let mut resent = 0;
        for _ in 0..self.burst_packets() {
            // Recheck at each actual send, not just at NACK admission.
            let mut payload = std::mem::take(&mut self.payload);
            let has_next = self
                .recovery
                .next_into(Instant::now().max(now), &mut payload);
            if !has_next {
                self.payload = payload;
                break;
            }
            let result = self.send_packet(socket, peer, cipher, PacketType::FrameChunk, &payload);
            self.payload = payload;
            result?;
            resent += 1;
        }
        if resent > 0 {
            self.retransmit_at = Some(
                Instant::now().max(now)
                    + self.burst_interval(resent * self.budget.max_udp_payload_bytes, 0),
            );
        }
        Ok(())
    }

    fn send_packet(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        packet_type: PacketType,
        payload: &[u8],
    ) -> Result<(), SessionError> {
        // The shared socket is marked AF41 once at bind. Never mutate its
        // traffic class per packet: cloned sockets share it across sessions.
        self.send_selected_packet(cipher, packet_type, payload, |bytes| {
            socket.send_to(bytes, peer)
        })
    }

    fn send_selected_packet(
        &mut self,
        cipher: &mut DatagramCipher,
        packet_type: PacketType,
        payload: &[u8],
        send: impl FnOnce(&[u8]) -> io::Result<usize>,
    ) -> Result<(), SessionError> {
        self.sequence = self.sequence.wrapping_add(1);
        let header = PacketHeader::new(packet_type, self.sequence, unix_ms_u32(), 0);
        let header = header.to_bytes();
        self.datagram.clear();
        self.datagram.extend_from_slice(&header);
        cipher.seal_into(payload, &header, &mut self.datagram)?;
        let observation = self.trace.as_ref().map(|trace| {
            let frame = match packet_type {
                PacketType::FrameHeader | PacketType::FrameChunk | PacketType::AudioFrame => {
                    payload
                        .get(..4)
                        .map(|bytes| {
                            u64::from(u32::from_le_bytes(bytes.try_into().expect("four bytes")))
                        })
                        .unwrap_or(0)
                }
                PacketType::Ping => {
                    TimestampStats::decode(payload).map_or(0, |stats| u64::from(stats.frame_id))
                }
                _ => 0,
            };
            let record = host_trace::Record {
                session: self.trace_session,
                sequence: self.sequence,
                kind: packet_type as u8,
                size: self.datagram.len(),
                frame,
                event: 1,
                keyframe: self.trace_keyframe
                    && matches!(
                        packet_type,
                        PacketType::FrameHeader | PacketType::FrameChunk | PacketType::Ping
                    ),
                ..Default::default()
            };
            trace.record(record);
            record
        });
        let result = send(&self.datagram);
        if let (Some(trace), Some(mut record)) = (&self.trace, observation) {
            match &result {
                Ok(size) => {
                    record.event = 2;
                    record.value = u64::try_from(*size).unwrap_or(u64::MAX);
                }
                Err(error) => {
                    record.event = 3;
                    record.value = error
                        .raw_os_error()
                        .map_or(0, |code| u64::from(code.unsigned_abs()));
                }
            }
            trace.record(record);
        }
        result?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn send_frame(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        width: u32,
        height: u32,
        frame: VideoFrame,
        session_origin: Instant,
    ) -> Result<(), SessionError> {
        if video_expired(&frame, Instant::now()) {
            return Err(SessionError::Io(io::Error::from(io::ErrorKind::TimedOut)));
        }
        if frame.is_key_frame && frame.data.len() > self.largest_keyframe {
            self.largest_keyframe = frame.data.len();
            if self.send_capacity > 0 && self.send_capacity < self.largest_keyframe {
                warn!(effective = self.send_capacity, largest_keyframe = self.largest_keyframe, "UDP send buffer below keyframe size; Linux: raise net.core.wmem_max; macOS: raise kern.ipc.maxsockbuf; bounded pacing remains enabled");
            }
        }
        let chunk_size = if self.recovery.enabled {
            self.budget.parity_chunk_bytes
        } else {
            self.budget.video_chunk_bytes
        };
        let chunk_count = frame.data.len().div_ceil(chunk_size);
        let frame_id = self.frame_id.wrapping_add(1);
        let header = FrameHeader {
            frame_id,
            width: width.min(u16::MAX as u32) as u16,
            height: height.min(u16::MAX as u32) as u16,
            is_key_frame: frame.is_key_frame,
            // Judged per frame: one encoded before the screen went still is active video,
            // however long a slow path held it back.
            screen_idle: self
                .idle_since
                .is_some_and(|since| frame.encode_started_at >= since),
            total_chunks: u16::try_from(chunk_count)
                .map_err(|_| SessionError::Store("encoded frame has too many chunks".into()))?,
            total_size: u32::try_from(frame.data.len())
                .map_err(|_| SessionError::Store("encoded frame is too large".into()))?,
        };
        let encoded_header = header.encode()?;
        self.frame_id = frame_id;
        self.trace_keyframe = frame.is_key_frame;
        if let Some(trace) = &self.trace {
            trace.record(host_trace::Record {
                session: self.trace_session,
                event: 20,
                frame: u64::from(frame_id),
                value: trace.time(frame.capture_at),
                keyframe: frame.is_key_frame,
                ..Default::default()
            });
        }
        self.send_packet(
            socket,
            peer,
            cipher,
            PacketType::FrameHeader,
            &encoded_header,
        )?;
        let parity = if self.recovery.enabled {
            // Both element types share one layout, so these in-place collects keep
            // the scratch allocation; the vector is empty, so `unreachable!` never runs.
            let mut chunks: Vec<&[u8]> = std::mem::take(&mut self.fec_chunks)
                .into_iter()
                .map::<&[u8], _>(|_| unreachable!())
                .collect();
            chunks.extend(frame.data.chunks(chunk_size));
            let parity = ferryx_rd_proto::build_parity(
                frame_id,
                &chunks,
                ferryx_rd_proto::parity_count_for(chunks.len(), self.recovery.redundancy()),
            );
            chunks.clear();
            self.fec_chunks = chunks
                .into_iter()
                .map::<&'static [u8], _>(|_| unreachable!())
                .collect();
            parity.into()
        } else {
            VecDeque::new()
        };
        let frame_data = if self.recovery.enabled {
            let shared = Arc::new(frame.data);
            self.recovery.retain_frame(
                frame_id,
                frame.encode_completed_at,
                Arc::clone(&shared),
                chunk_size,
            );
            PendingFrameData::Shared(shared)
        } else {
            PendingFrameData::Owned(frame.data)
        };
        self.pending = Some(PendingVideo {
            data: frame_data,
            is_key_frame: frame.is_key_frame,
            capture_at: frame.capture_at,
            encode_started_at: frame.encode_started_at,
            encode_completed_at: frame.encode_completed_at,
            index: 0,
            chunk_size,
            parity,
            frame_id,
            session_origin,
            next_at: Instant::now(),
        });
        self.send_video_burst(socket, peer, cipher)?;
        // Small standalone sends retain the synchronous packetizer contract;
        // live sessions return after each bounded burst for audio dispatch.
        while !self.incremental && self.pending.is_some() {
            self.send_video_burst(socket, peer, cipher)?;
        }
        Ok(())
    }

    fn send_video_burst(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
    ) -> Result<(), SessionError> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(());
        };
        // Expiry is decided once, at admission. Once the header is on the wire the client
        // holds part of this frame: abandoning it breaks the reference chain and corrupts
        // the picture until the next IDR, which costs far more than finishing late.
        let chunks = pending.data.len().div_ceil(pending.chunk_size);
        let end = (pending.index + self.burst_packets()).min(chunks);
        #[cfg(target_os = "linux")]
        let mut batch = std::mem::take(&mut self.batch);
        #[cfg(target_os = "linux")]
        let batching = end - pending.index > 2 && self.trace.is_none();
        #[cfg(target_os = "linux")]
        if batching {
            batch.resize_with(batch.len().max(end - pending.index), || {
                Vec::with_capacity(self.budget.max_udp_payload_bytes)
            });
        }
        #[cfg(target_os = "macos")]
        self.send_mac_audio(socket, peer, cipher)?;
        for index in pending.index..end {
            let data = pending.data.as_slice();
            let bytes = &data
                [index * pending.chunk_size..((index + 1) * pending.chunk_size).min(data.len())];
            let mut payload = std::mem::take(&mut self.payload);
            payload.clear();
            payload.extend_from_slice(&pending.frame_id.to_le_bytes());
            payload.extend_from_slice(&(index as u16).to_le_bytes());
            payload.extend_from_slice(bytes);
            #[cfg(target_os = "linux")]
            let sent = if batching {
                self.send_selected_packet(cipher, PacketType::FrameChunk, &payload, |bytes| {
                    let datagram = &mut batch[index - pending.index];
                    datagram.clear();
                    datagram.extend_from_slice(bytes);
                    Ok(bytes.len())
                })
            } else {
                self.send_packet(socket, peer, cipher, PacketType::FrameChunk, &payload)
            };
            #[cfg(not(target_os = "linux"))]
            let sent = self.send_packet(socket, peer, cipher, PacketType::FrameChunk, &payload);
            self.payload = payload;
            #[cfg(target_os = "linux")]
            if let Err(error) = sent {
                self.batch = batch;
                return Err(error);
            }
            #[cfg(not(target_os = "linux"))]
            sent?;
        }
        #[cfg(target_os = "linux")]
        {
            let count = if batching { end - pending.index } else { 0 };
            if batching && count > 0 {
                let result =
                    ferryx_rd_net::udp_gcm::send_datagram_batch(socket, peer, &batch[..count]);
                self.batch = batch;
                if result? != count {
                    return Err(SessionError::Io(io::Error::from(io::ErrorKind::WouldBlock)));
                }
            } else {
                self.batch = batch;
            }
        }
        let sent_bytes = (end - pending.index) * self.budget.max_udp_payload_bytes;
        pending.index = end;
        if end < chunks {
            pending.next_at = paced_next(
                pending.next_at,
                Instant::now(),
                self.burst_interval(sent_bytes, pending.data.len()),
            );
            self.pending = Some(pending);
            return Ok(());
        }
        if !pending.parity.is_empty() {
            for _ in 0..self.burst_packets() {
                let Some(parity) = pending.parity.pop_front() else {
                    break;
                };
                self.send_packet(
                    socket,
                    peer,
                    cipher,
                    PacketType::FrameParity,
                    &parity.encode()?,
                )?;
            }
            pending.next_at = paced_next(
                pending.next_at,
                Instant::now(),
                self.burst_interval(
                    self.burst_packets() * self.budget.max_udp_payload_bytes,
                    pending.data.len(),
                ),
            );
            self.pending = Some(pending);
            return Ok(());
        }
        let stats = TimestampStats {
            frame_id: pending.frame_id,
            capture_us: monotonic_us(pending.session_origin, pending.capture_at),
            encode_start_us: monotonic_us(pending.session_origin, pending.encode_started_at),
            encode_end_us: monotonic_us(pending.session_origin, pending.encode_completed_at),
            send_us: monotonic_us(pending.session_origin, Instant::now()),
        };
        if let Some(applied) = &self.input_echo {
            let echo = applied.lock().expect("input echo poisoned").for_frame(
                pending.frame_id,
                pending.capture_at,
                pending.session_origin,
            );
            if let Some(echo) = echo {
                self.send_packet(socket, peer, cipher, PacketType::Ping, &echo.encode())?;
            }
        }
        self.send_packet(socket, peer, cipher, PacketType::Ping, &stats.encode())?;
        if pending.is_key_frame {
            self.needs_keyframe = false;
            self.last_idr_request = None;
            self.idr_limiter.keyframe_sent();
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn send_mac_audio(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
    ) -> Result<(), SessionError> {
        let packet = self.mac_audio.as_ref().and_then(|slot| {
            let packet = slot.take_timed(Instant::now());
            let skipped = slot.skipped.swap(0, Ordering::Relaxed);
            if !self.audio_opus_enabled {
                self.audio_frame_id = self.audio_frame_id.wrapping_add(skipped);
            }
            packet
        });
        if let Some((captured_at, bytes)) = packet {
            self.audio_capture_at = Some(captured_at);
            self.send_audio(socket, peer, cipher, &bytes)?;
        }
        Ok(())
    }

    fn burst_packets(&self) -> usize {
        (self.send_capacity / (self.budget.max_udp_payload_bytes * 4)).clamp(2, 8)
    }

    /// Pacing gap after `bytes` of a frame `frame_bytes` long.
    ///
    /// The rate is a 4x catch-up over the encoder target, raised so the whole frame always
    /// fits in half of [`VIDEO_SEND_DEADLINE`], and capped by the observed socket capacity
    /// per 2 ms (small buffers still slow bursts down). Tying pacing to the encoder target
    /// alone let a low ABR rate make large delta frames miss their own deadline: every miss
    /// cost an IDR and read as loss, which lowered the target and slowed pacing again.
    fn burst_interval(&self, bytes: usize, frame_bytes: usize) -> Duration {
        let target_rate = f64::from(self.bitrate.max(1_000_000)) * 4.0;
        let frame_rate = frame_bytes as f64 * 8.0 / (VIDEO_SEND_DEADLINE.as_secs_f64() / 2.0);
        let capacity_rate =
            self.send_capacity.max(self.budget.max_udp_payload_bytes) as f64 * 8.0 / 0.002;
        let rate = target_rate.max(frame_rate).min(capacity_rate);
        Duration::from_secs_f64(bytes as f64 * 8.0 / rate)
    }

    fn invalidate_reference(&mut self, pipeline: &PipelineSlot) {
        self.pending = None;
        self.needs_keyframe = true;
        self.request_recovery(pipeline, Instant::now());
    }

    fn request_recovery(&mut self, pipeline: &PipelineSlot, now: Instant) {
        if self.idr_limiter.owed() {
            self.needs_keyframe = true;
        }
        if self.needs_keyframe
            && self
                .last_idr_request
                .map_or(true, |last| now.duration_since(last) >= IDR_RETRY_INTERVAL)
            && !self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.is_key_frame)
        {
            match request_forced_idr(&self.idr_limiter, pipeline, now) {
                // Only a granted request starts the retry clock; a rejected one is
                // owed by the limiter and retried as soon as its budget opens.
                Ok(true) => self.last_idr_request = Some(now),
                Ok(false) => {}
                Err(error) => {
                    self.last_idr_request = Some(now);
                    warn!(%error, "transport IDR request failed");
                }
            }
        }
    }

    fn send_cursor(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        cursor: &CursorUpdate,
        shape_id: Option<u32>,
    ) -> Result<(), SessionError> {
        let payload = cursor.encode_with_shape(shape_id)?;
        self.send_packet(socket, peer, cipher, PacketType::CursorUpdate, &payload)
    }

    fn send_audio(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        bytes: &[u8],
    ) -> Result<(), SessionError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let captured_at = self.audio_capture_at.take().unwrap_or_else(Instant::now);
        if self.audio_opus_enabled {
            let buffered = self
                .audio_opus
                .as_ref()
                .map_or(0, |encoder| encoder.buffered_frames());
            let expected = self
                .audio_next_capture_at
                .map(|at| at + Duration::from_micros(buffered as u64 * 1_000_000 / 48_000));
            if let Some(next) = expected.filter(|next| {
                captured_at.saturating_duration_since(*next) >= Duration::from_millis(10)
            }) {
                let missing = captured_at.saturating_duration_since(next).as_micros() / 10_000;
                self.audio_frame_id = self
                    .audio_frame_id
                    .wrapping_add(missing.min(u128::from(u32::MAX)) as u32);
                self.audio_opus = None;
                self.audio_next_capture_at = Some(captured_at);
            } else if buffered == 0 {
                self.audio_next_capture_at = Some(captured_at);
            }
        }
        if self.audio_next_capture_at.is_none() {
            self.audio_next_capture_at = Some(captured_at);
        }
        if self.audio_opus_enabled {
            let mut encoder = match self.audio_opus.take() {
                Some(encoder) => encoder,
                None => crate::audio_opus::AudioOpusEncoder::new()
                    .map_err(|error| SessionError::Store(format!("Opus encoder: {error}")))?,
            };
            let encode_result = encoder.encode_pcm_into(bytes, |packet| {
                let mut payload = std::mem::take(&mut self.audio_opus_payload);
                payload.clear();
                payload.push(1); // AUDIO_OPUS: restricted-lowdelay Opus, 48k stereo, 10ms.
                payload.extend_from_slice(packet);
                let sent = self.send_timed_audio_payload(socket, peer, cipher, &payload);
                self.audio_opus_payload = payload;
                sent?;
                self.audio_next_capture_at = self
                    .audio_next_capture_at
                    .map(|at| at + Duration::from_millis(10));
                Ok::<(), SessionError>(())
            });
            self.audio_opus = Some(encoder);
            encode_result
                .map_err(|error| SessionError::Store(format!("Opus encode: {error}")))??;
            return Ok(());
        }
        self.audio_next_capture_at = Some(captured_at);
        self.send_timed_audio_payload(socket, peer, cipher, bytes)
    }

    fn send_timed_audio_payload(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        bytes: &[u8],
    ) -> Result<(), SessionError> {
        if self.audio_source_time_enabled {
            let origin = self
                .audio_session_origin
                .expect("negotiated audio session origin");
            let capture = self.audio_next_capture_at.expect("audio capture timestamp");
            let mut payload = std::mem::take(&mut self.audio_timed_payload);
            ferryx_rd_proto::write_audio_source_prefix_into(
                bytes,
                monotonic_us(origin, capture),
                Capabilities::AUDIO_SOURCE_TIME,
                &mut payload,
            );
            let sent = self.send_audio_payload(socket, peer, cipher, &payload);
            self.audio_timed_payload = payload;
            sent
        } else {
            self.send_audio_payload(socket, peer, cipher, bytes)
        }
    }

    fn send_audio_payload(
        &mut self,
        socket: &UdpSocket,
        peer: SocketAddr,
        cipher: &mut DatagramCipher,
        bytes: &[u8],
    ) -> Result<(), SessionError> {
        self.audio_frame_id = self.audio_frame_id.wrapping_add(1);
        let fragment_size = self.budget.audio_fragment_bytes;
        let fragment_count = bytes.len().div_ceil(fragment_size);
        let fragment_count = u16::try_from(fragment_count)
            .map_err(|_| SessionError::Store("audio frame has too many fragments".into()))?;
        for (index, data) in bytes.chunks(fragment_size).enumerate() {
            let header = AudioFragmentHeader {
                frame_id: self.audio_frame_id,
                fragment_index: index as u16,
                fragment_count,
            }
            .to_bytes()?;
            let mut payload = std::mem::take(&mut self.payload);
            payload.clear();
            payload.extend_from_slice(&header);
            payload.extend_from_slice(data);
            let sent = self.send_packet(socket, peer, cipher, PacketType::AudioFrame, &payload);
            self.payload = payload;
            sent?;
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
type PlatformInput = InputInjector;
#[cfg(target_os = "windows")]
type PlatformInput = WindowsInputInjector;
#[cfg(target_os = "linux")]
type PlatformInput = LinuxInputInjector;

type InputJob = Box<dyn FnOnce(&mut PlatformInput) + Send>;

enum QueuedInput {
    Job(InputJob),
    Event(u32, InputEvent),
}

#[derive(Default)]
struct InputQueue {
    pending: std::collections::VecDeque<QueuedInput>,
    closed: bool,
}

impl InputQueue {
    fn coalesce(&mut self, sequence: u32, event: &InputEvent) -> bool {
        let Some(QueuedInput::Event(previous_sequence, previous)) = self.pending.back_mut() else {
            return false;
        };
        if previous.event_type != event.event_type || previous.modifiers != event.modifiers {
            return false;
        }
        match event.event_type {
            ferryx_rd_proto::InputEventType::MouseMove => {
                previous.x = event.x;
                previous.y = event.y;
            }
            ferryx_rd_proto::InputEventType::RelativeMove => {
                previous.scroll_dx += event.scroll_dx;
                previous.scroll_dy += event.scroll_dy;
            }
            ferryx_rd_proto::InputEventType::ScrollWheel => {
                if previous.key_code != event.key_code {
                    return false;
                }
                previous.scroll_dx += event.scroll_dx;
                previous.scroll_dy += event.scroll_dy;
            }
            _ => return false,
        }
        *previous_sequence = sequence;
        true
    }
}

#[derive(Default)]
struct AppliedInput {
    history: VecDeque<(u64, Instant)>,
}

impl AppliedInput {
    fn record(&mut self, sequence: u64, at: Instant) {
        if self
            .history
            .back()
            .map_or(true, |(previous, _)| sequence > *previous)
        {
            if self.history.len() == 256 {
                self.history.pop_front();
            }
            self.history.push_back((sequence, at));
        }
    }

    fn for_frame(
        &self,
        frame_id: u32,
        captured: Instant,
        origin: Instant,
    ) -> Option<ferryx_rd_proto::InputEcho> {
        let &(sequence, injected) = self.history.iter().rev().find(|(_, at)| captured > *at)?;
        Some(ferryx_rd_proto::InputEcho {
            frame_id,
            last_applied_input_seq: sequence,
            injection_timestamp_us: monotonic_us(origin, injected),
        })
    }
}

#[cfg(test)]
mod applied_input_tests {
    use super::*;

    #[test]
    fn echo_is_monotonic_and_requires_capture_after_injection() {
        let origin = Instant::now();
        let injected = origin + Duration::from_micros(100);
        let mut applied = AppliedInput::default();
        assert!(applied.for_frame(1, injected, origin).is_none());
        applied.record(10, injected);
        applied.record(9, injected + Duration::from_micros(10));
        assert!(applied.for_frame(1, origin, origin).is_none());
        assert!(applied.for_frame(1, injected, origin).is_none());
        let echo = applied
            .for_frame(2, injected + Duration::from_micros(1), origin)
            .unwrap();
        assert_eq!(echo.last_applied_input_seq, 10);
        assert_eq!(echo.injection_timestamp_us, 100);
        applied.record(11, injected + Duration::from_micros(20));
        // A newer injection must not hide an older eligible capture.
        assert_eq!(
            applied
                .for_frame(3, injected + Duration::from_micros(15), origin)
                .unwrap()
                .last_applied_input_seq,
            10
        );
        assert_eq!(
            applied
                .for_frame(4, injected + Duration::from_micros(21), origin)
                .unwrap()
                .last_applied_input_seq,
            11
        );
    }
}

struct InputDispatch {
    ack_tx: mpsc::Sender<InputAckMessage>,
    applied: Arc<Mutex<AppliedInput>>,
    queue: Arc<(Mutex<InputQueue>, std::sync::Condvar)>,
    acks: Receiver<InputAckMessage>,
    completed: thread::JoinHandle<()>,
    /// False when the platform injector could not be created.
    available: bool,
    /// Attached only by a synthetic test host: every event the host accepts is
    /// recorded here, on both the TCP and the UDP input lane, before any
    /// platform injection is attempted.
    #[cfg(feature = "testing")]
    recorder: Option<Arc<SyntheticHostObserver>>,
}

/// What an input worker drives.
///
/// A synthetic test host records accepted input without touching a platform
/// injector, so its contract tests need neither uinput access, accessibility
/// permission nor a display.
enum InputWorker {
    Platform(Box<PlatformInput>),
    /// The platform injector could not be created: the session still streams, and the guest
    /// is told it holds no keyboard or mouse.
    Unavailable,
    /// A synthetic test host: accepted input is recorded by the dispatch, and
    /// nothing is injected.
    #[cfg(feature = "testing")]
    RecordOnly,
}

impl InputWorker {
    /// Injects one accepted event; a recording worker has nothing to drive.
    fn inject(&mut self, event: &InputEvent) -> bool {
        match self {
            Self::Platform(input) => inject_input(event, |event| input.inject(event)),
            Self::Unavailable => false,
            #[cfg(feature = "testing")]
            Self::RecordOnly => true,
        }
    }

    fn reset(&mut self) {
        match self {
            Self::Platform(input) => reset_input(input),
            Self::Unavailable => {}
            #[cfg(feature = "testing")]
            Self::RecordOnly => {}
        }
    }

    #[cfg(target_os = "linux")]
    fn flush_idle_text(&mut self, now: Instant) {
        match self {
            Self::Platform(input) => input.flush_idle_text(now),
            Self::Unavailable => {}
            #[cfg(feature = "testing")]
            Self::RecordOnly => {}
        }
    }
}

/// Drains the bounded input queue until the session closes it.
fn run_input_worker(
    input: &mut InputWorker,
    worker_queue: &Arc<(Mutex<InputQueue>, std::sync::Condvar)>,
    worker_ack_tx: &mpsc::Sender<InputAckMessage>,
) {
    let (lock, changed) = &**worker_queue;
    let mut mirror = ferryx_rd_proto::PointerMirrorDetector::default();
    loop {
        let mut queue = lock.lock().expect("input queue poisoned");
        while queue.pending.is_empty() && !queue.closed {
            let (next, timeout) = changed
                .wait_timeout(queue, Duration::from_millis(5))
                .expect("input queue poisoned");
            queue = next;
            if timeout.timed_out() {
                drop(queue);
                #[cfg(target_os = "linux")]
                input.flush_idle_text(Instant::now());
                queue = lock.lock().expect("input queue poisoned");
            }
        }
        let Some(job) = queue.pending.pop_front() else {
            break;
        };
        changed.notify_all();
        drop(queue);
        match job {
            // A synthetic host owns no injector, so a platform job (geometry
            // refresh, pointer reset) has nothing to apply and is dropped.
            QueuedInput::Job(job) => match input {
                InputWorker::Platform(platform) => job(platform),
                InputWorker::Unavailable => {}
                #[cfg(feature = "testing")]
                InputWorker::RecordOnly => {}
            },
            QueuedInput::Event(sequence, event) => {
                if let Some((x, y)) = mirror.observe(&event, Instant::now()) {
                    warn!(
                        sequence, kind = ?event.event_type, from_x = x, from_y = y,
                        to_x = event.x, to_y = event.y,
                        "remote desktop host received a vertically mirrored pointer"
                    );
                }
                let success = input.inject(&event);
                if let Some(ack) = input_ack(sequence, &event, success) {
                    if worker_ack_tx.send(ack).is_err() {
                        break;
                    }
                }
            }
        }
    }
    input.reset();
}

fn input_ack(sequence: u32, event: &InputEvent, success: bool) -> Option<InputAckMessage> {
    let motion = matches!(
        event.event_type,
        ferryx_rd_proto::InputEventType::MouseMove | ferryx_rd_proto::InputEventType::RelativeMove
    );
    (!success || !motion).then_some(InputAckMessage {
        sequence,
        success,
        error_code: if success { 0 } else { 1 },
    })
}

fn reset_input(input: &mut PlatformInput) {
    let event = InputEvent {
        event_type: ferryx_rd_proto::InputEventType::Reset,
        x: 0.0,
        y: 0.0,
        key_code: 0,
        modifiers: ferryx_rd_proto::Modifiers::empty(),
        scroll_dx: 0.0,
        scroll_dy: 0.0,
    };
    inject_input(&event, |event| input.inject(event));
}

impl InputDispatch {
    fn start(
        create: impl FnOnce() -> Result<PlatformInput, SessionError> + Send + 'static,
    ) -> Result<Self, SessionError> {
        let applied = Arc::new(Mutex::new(AppliedInput::default()));
        let queue = Arc::new((Mutex::new(InputQueue::default()), std::sync::Condvar::new()));
        let worker_queue = queue.clone();
        // Acknowledgements are small and must not block input behind TLS writes.
        // Discrete jobs remain bounded by the queue; motion success produces no ACK.
        let (ack_tx, acks) = mpsc::channel();
        let worker_ack_tx = ack_tx.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let completed = thread::Builder::new()
            .name("maho-input".into())
            .spawn(move || {
                let mut input = match create() {
                    Ok(input) => {
                        let _ = ready_tx.send(true);
                        InputWorker::Platform(Box::new(input))
                    }
                    Err(error) => {
                        warn!(%error, "input injection unavailable; serving this session view-only");
                        let _ = ready_tx.send(false);
                        InputWorker::Unavailable
                    }
                };
                run_input_worker(&mut input, &worker_queue, &worker_ack_tx);
            })?;
        let available = ready_rx.recv().map_err(|_| SessionError::MediaStopped)?;
        Ok(Self {
            ack_tx,
            applied,
            queue,
            acks,
            completed,
            available,
            #[cfg(feature = "testing")]
            recorder: None,
        })
    }

    /// Starts a worker that records accepted input into `recorder` and injects
    /// nothing. Dev-only, for a synthetic test host.
    #[cfg(feature = "testing")]
    fn start_recording(recorder: Arc<SyntheticHostObserver>) -> Result<Self, SessionError> {
        let applied = Arc::new(Mutex::new(AppliedInput::default()));
        let queue = Arc::new((Mutex::new(InputQueue::default()), std::sync::Condvar::new()));
        let worker_queue = queue.clone();
        let (ack_tx, acks) = mpsc::channel();
        let worker_ack_tx = ack_tx.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), SessionError>>(1);
        let completed = thread::Builder::new()
            .name("maho-input-synthetic".into())
            .spawn(move || {
                let _ = ready_tx.send(Ok(()));
                let mut input = InputWorker::RecordOnly;
                run_input_worker(&mut input, &worker_queue, &worker_ack_tx);
            })?;
        ready_rx.recv().map_err(|_| SessionError::MediaStopped)??;
        Ok(Self {
            ack_tx,
            applied,
            queue,
            acks,
            completed,
            available: true,
            recorder: Some(recorder),
        })
    }

    #[cfg(feature = "testing")]
    fn record(&self, events: &[InputEvent]) {
        if let Some(recorder) = &self.recorder {
            recorder.record_inputs(events);
        }
    }

    /// Withdraws the input permissions this host cannot honour. Applies to what the session
    /// is told and enforces, never to the grant stored for the pairing.
    fn limit(&self, permissions: GuestPermissions) -> GuestPermissions {
        GuestPermissions {
            keyboard: permissions.keyboard && self.available,
            mouse: permissions.mouse && self.available,
            ..permissions
        }
    }

    fn enqueue(&self, job: QueuedInput) -> Result<(), SessionError> {
        let (lock, changed) = &*self.queue;
        let mut queue = lock.lock().expect("input queue poisoned");
        if let QueuedInput::Event(sequence, event) = &job {
            if queue.coalesce(*sequence, event) {
                return Ok(());
            }
        }
        let (mut queue, timeout) = changed
            .wait_timeout_while(queue, Duration::from_millis(250), |q| {
                q.pending.len() >= 256 && !q.closed
            })
            .expect("input queue poisoned");
        if queue.closed || (timeout.timed_out() && queue.pending.len() >= 256) {
            warn!("input injector unavailable after bounded queue wait; closing session");
            return Err(SessionError::MediaStopped);
        }
        queue.pending.push_back(job);
        changed.notify_all();
        Ok(())
    }

    fn dispatch(
        &self,
        job: impl FnOnce(&mut PlatformInput) + Send + 'static,
    ) -> Result<(), SessionError> {
        self.enqueue(QueuedInput::Job(Box::new(job)))
    }

    fn inject_batch(
        &self,
        sequence: u32,
        input_sequence: u64,
        events: Vec<InputEvent>,
    ) -> Result<(), SessionError> {
        if events.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "testing")]
        self.record(&events);
        let applied = self.applied.clone();
        let ack_tx = self.ack_tx.clone();
        self.dispatch(move |input| {
            let mut success = true;
            for event in events {
                let injected = inject_input(&event, |event| input.inject(event));
                success &= injected;
                if let Some(ack) = input_ack(sequence, &event, injected) {
                    if ack_tx.send(ack).is_err() {
                        return;
                    }
                }
            }
            if success {
                applied
                    .lock()
                    .expect("input echo poisoned")
                    .record(input_sequence, Instant::now());
            } else {
                warn!(sequence, "input batch failed; no input echo recorded");
            }
        })
    }

    fn inject(&self, sequence: u32, event: InputEvent) -> Result<(), SessionError> {
        #[cfg(feature = "testing")]
        self.record(std::slice::from_ref(&event));
        self.enqueue(QueuedInput::Event(sequence, event))
    }

    fn inject_unicode_text(&self, text: String) -> Result<(), SessionError> {
        self.dispatch(move |input| {
            inject_unicode_with_fallback(
                input,
                &text,
                |injector, bulk| injector.inject_unicode_text(bulk),
                |injector, fallback| injector.inject(fallback),
            );
        })
    }

    fn stop(self) {
        let (lock, changed) = &*self.queue;
        lock.lock().expect("input queue poisoned").closed = true;
        changed.notify_all();
        if !join_with_deadline(self.completed, SENDER_JOIN_TIMEOUT) {
            warn!("input worker did not exit before teardown deadline");
        }
    }
}

fn inject_input<E: std::fmt::Display>(
    event: &InputEvent,
    inject: impl FnOnce(&InputEvent) -> Result<(), E>,
) -> bool {
    tracing::trace!(?event, "Host received input event");
    match inject(event) {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "input event was not injected");
            false
        }
    }
}

/// Dispatches bulk UTF-8 Unicode text to the platform injector, falling back
/// cleanly to per-UTF-16 `InputEvent::unicode_char` events if the bulk path fails.
fn inject_unicode_with_fallback<T: ?Sized, E1: std::fmt::Display, E2: std::fmt::Display>(
    target: &mut T,
    text: &str,
    bulk: impl FnOnce(&mut T, &str) -> Result<(), E1>,
    mut per_char: impl FnMut(&mut T, &InputEvent) -> Result<(), E2>,
) -> bool {
    match bulk(target, text) {
        Ok(()) => true,
        Err(error) => {
            warn!(%error, "bulk unicode text injection failed; falling back to UnicodeChar");
            let mut all_ok = true;
            for unit in text.encode_utf16() {
                let fallback = InputEvent::unicode_char(unit, 0.0, 0.0);
                if !inject_input(&fallback, |event| per_char(target, event)) {
                    all_ok = false;
                    break;
                }
            }
            all_ok
        }
    }
}

/// Bounded chunk reassembly for incoming `ControlMessage::ClipboardTextChunk`.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
#[derive(Default)]
struct ClipboardTextAssembly {
    active: Option<(u32, usize, Instant, Vec<u8>)>,
    used: HashSet<u32>,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
impl ClipboardTextAssembly {
    fn cancel(&mut self) {
        self.active = None;
    }

    fn expire(&mut self, now: Instant) {
        if self.active.as_ref().is_some_and(|(_, _, started, _)| {
            now.saturating_duration_since(*started) >= Duration::from_secs(5)
        }) {
            self.cancel();
        }
    }

    fn push(&mut self, chunk: ClipboardTextChunk, now: Instant) -> io::Result<Option<String>> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid clipboard text chunk transfer",
            )
        };
        self.expire(now);
        let total = chunk.total_bytes as usize;
        if total == 0
            || total > MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize
            || chunk.utf8_bytes.is_empty()
            || chunk.utf8_bytes.len() > MAX_CLIPBOARD_TEXT_CHUNK_BYTES
        {
            self.cancel();
            return Err(invalid());
        }
        if chunk.offset == 0 {
            if self.used.len() >= 65536 || !self.used.insert(chunk.transfer_id) {
                self.cancel();
                return Err(invalid());
            }
            let initial_cap = total.min(MAX_CLIPBOARD_TEXT_CHUNK_BYTES);
            self.active = Some((
                chunk.transfer_id,
                total,
                now,
                Vec::with_capacity(initial_cap),
            ));
        }
        let Some((id, expected, _, bytes)) = self.active.as_mut() else {
            return Err(invalid());
        };
        if *id != chunk.transfer_id
            || *expected != total
            || bytes.len() != chunk.offset as usize
            || bytes.len() + chunk.utf8_bytes.len() > total
        {
            self.cancel();
            return Err(invalid());
        }
        bytes.extend_from_slice(&chunk.utf8_bytes);
        if bytes.len() != total {
            return Ok(None);
        }
        let (_, _, _, bytes) = self.active.take().ok_or_else(invalid)?;
        String::from_utf8(bytes).map(Some).map_err(|_| invalid())
    }
}

/// Encodes an outgoing host clipboard text update using legacy 4 KiB
/// `ClipboardSyncUpdate` when small, or 64 KiB `ClipboardTextChunk` messages
/// when the peer negotiated `Capabilities::CLIPBOARD_TEXT_CHUNK`.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn encode_outgoing_clipboard_text(
    text: String,
    peer_caps: Capabilities,
    host_caps: Capabilities,
    next_transfer_id: &mut u32,
) -> Result<Vec<ControlMessage>, SessionError> {
    if text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
        return Ok(vec![ControlMessage::ClipboardSyncUpdate(
            ClipboardSyncUpdate {
                request_id: 0,
                direction: ClipboardSyncDirection::HostToClient,
                origin: ClipboardSyncOrigin::LocalPasteboard,
                text,
            },
        )]);
    }
    if text.len() > MAX_CLIPBOARD_TEXT_CHUNK_TOTAL_BYTES as usize
        || !peer_caps.contains(Capabilities::CLIPBOARD_TEXT_CHUNK)
        || !host_caps.contains(Capabilities::CLIPBOARD_TEXT_CHUNK)
    {
        debug!(
            bytes = text.len(),
            "dropping oversized host clipboard text for peer without CLIPBOARD_TEXT_CHUNK"
        );
        return Ok(Vec::new());
    }
    let transfer_id = next_transfer_id
        .checked_add(1)
        .ok_or(SessionError::MediaStopped)?;
    *next_transfer_id = transfer_id;
    let bytes = text.as_bytes();
    let total_bytes = bytes.len() as u32;
    let mut messages = Vec::with_capacity(bytes.len().div_ceil(MAX_CLIPBOARD_TEXT_CHUNK_BYTES));
    for (index, chunk) in bytes.chunks(MAX_CLIPBOARD_TEXT_CHUNK_BYTES).enumerate() {
        messages.push(ControlMessage::ClipboardTextChunk(ClipboardTextChunk {
            transfer_id,
            total_bytes,
            offset: (index * MAX_CLIPBOARD_TEXT_CHUNK_BYTES) as u32,
            utf8_bytes: chunk.to_vec(),
        }));
    }
    Ok(messages)
}

/// Whether `event` is a `KeyDown` for C (`8`) or X (`7`) with Command or Control.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn is_copy_or_cut_keystroke(event: &InputEvent) -> bool {
    event.event_type == ferryx_rd_proto::InputEventType::KeyDown
        && matches!(event.key_code, 7 | 8)
        && (event
            .modifiers
            .contains(ferryx_rd_proto::Modifiers::COMMAND)
            || event
                .modifiers
                .contains(ferryx_rd_proto::Modifiers::CONTROL))
}

/// Poll schedule supporting expedited 60ms / 180ms checks right after a remote
/// copy or cut shortcut so host -> client clipboard sync feels instant.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
struct ClipboardPollSchedule {
    next_text_poll: Instant,
    next_image_poll: Instant,
    fast_text_polls: VecDeque<Instant>,
    fast_image_polls: VecDeque<Instant>,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
impl ClipboardPollSchedule {
    const FAST_OFFSETS: [Duration; 2] = [Duration::from_millis(60), Duration::from_millis(180)];

    fn new(now: Instant) -> Self {
        Self {
            next_text_poll: now,
            next_image_poll: now,
            fast_text_polls: VecDeque::new(),
            fast_image_polls: VecDeque::new(),
        }
    }

    fn schedule_fast_polls(&mut self, now: Instant) {
        let first = now + Self::FAST_OFFSETS[0];
        let second = now + Self::FAST_OFFSETS[1];
        self.fast_text_polls = VecDeque::from([first, second]);
        self.fast_image_polls = VecDeque::from([first, second]);
        self.next_text_poll = self.next_text_poll.min(first);
        self.next_image_poll = self.next_image_poll.min(first);
    }

    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn take_text_due(&mut self, now: Instant, normal_interval: Duration) -> bool {
        Self::take_due(
            &mut self.next_text_poll,
            &mut self.fast_text_polls,
            now,
            normal_interval,
        )
    }

    fn take_image_due(&mut self, now: Instant, normal_interval: Duration) -> bool {
        Self::take_due(
            &mut self.next_image_poll,
            &mut self.fast_image_polls,
            now,
            normal_interval,
        )
    }

    fn take_due(
        next_poll: &mut Instant,
        fast_polls: &mut VecDeque<Instant>,
        now: Instant,
        normal_interval: Duration,
    ) -> bool {
        if now < *next_poll {
            return false;
        }
        while fast_polls.front().is_some_and(|&at| at <= now) {
            fast_polls.pop_front();
        }
        *next_poll = fast_polls
            .pop_front()
            .map_or(now + normal_interval, |next| {
                next.min(now + normal_interval)
            });
        true
    }
}

fn split_packet(packet: &[u8]) -> Result<(PacketHeader, &[u8]), SessionError> {
    if packet.len() < PacketHeader::SIZE {
        return Err(SessionError::Codec(
            ferryx_rd_proto::CodecError::Truncated {
                field: "packet header",
                needed: PacketHeader::SIZE,
                remaining: packet.len(),
            },
        ));
    }
    let header = PacketHeader::decode(&packet[..PacketHeader::SIZE])?;
    Ok((header, &packet[PacketHeader::SIZE..]))
}

fn send_tcp_packet(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    packet_type: PacketType,
    payload: &[u8],
) -> Result<(), SessionError> {
    let mut packet = PacketHeader::new(packet_type, 0, unix_ms_u32(), 0).encode()?;
    packet.extend_from_slice(payload);
    stream.write_frame(&packet)?;
    Ok(())
}

/// Sits next to the pairing store, so every host install keeps its own restore record.
const DISPLAY_MODE_RESTORE_FILE: &str = "display-modes.json";

/// Unit tests run on developer machines; they must never switch the real display.
fn display_mode_backend() -> Arc<dyn crate::display_mode::DisplayModeBackend> {
    if cfg!(test) {
        Arc::new(UnsupportedBackend)
    } else {
        crate::display_mode::platform_backend()
    }
}

fn send_tcp_control(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    message: ControlMessage,
) -> Result<(), SessionError> {
    send_tcp_packet(stream, PacketType::Control, &message.encode()?)
}

/// Longest the authenticated control loop waits for TCP or UDP readiness.
const CONTROL_READ_WAIT: Duration = Duration::from_millis(5);

/// Waits up to `timeout` for the control socket or, when given, the shared UDP
/// socket. `true` means the TLS read should run now: the control socket is
/// readable (or hung up), or `poll` failed and the read falls back to the
/// socket's own timeout. UDP readiness alone returns `false`, so the loop
/// drains datagrams without first blocking in a TLS read.
fn control_socket_ready(tcp: &TcpStream, udp: Option<&UdpSocket>, timeout: Duration) -> bool {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};
    let Ok(timeout) = Timespec::try_from(timeout) else {
        return true;
    };
    let mut fds = [
        PollFd::new(tcp, PollFlags::IN),
        PollFd::new(tcp, PollFlags::empty()),
    ];
    let count = match udp {
        Some(udp) => {
            fds[1] = PollFd::new(udp, PollFlags::IN);
            2
        }
        None => 1,
    };
    match poll(&mut fds[..count], Some(&timeout)) {
        Ok(_) => !fds[0].revents().is_empty(),
        Err(_) => true,
    }
}

/// One TLS read step that never waits. After a read returned a frame, more may
/// be buffered above the socket where `poll` cannot see them; this drains them
/// without blocking for the read timeout once none remain.
fn read_frame_nonblocking(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
) -> Result<Option<Vec<u8>>, TlsPskError> {
    stream
        .ssl_stream()
        .get_ref()
        .set_nonblocking(true)
        .map_err(TlsPskError::Io)?;
    let read = stream.read_frame_step();
    stream
        .ssl_stream()
        .get_ref()
        .set_nonblocking(false)
        .map_err(TlsPskError::Io)?;
    read
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn report_clipboard_text<E: std::fmt::Display>(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    polled: Result<Option<String>, E>,
    peer_caps: Capabilities,
    host_caps: Capabilities,
    text_transfer_id: &mut u32,
) -> Result<(), SessionError> {
    match polled {
        Ok(Some(text)) => {
            debug!(bytes = text.len(), "clipboard change detected");
            let messages =
                encode_outgoing_clipboard_text(text, peer_caps, host_caps, text_transfer_id)?;
            for msg in messages {
                send_tcp_control(stream, msg)?;
            }
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => {
            debug!(%error, "clipboard poll failed");
            Ok(())
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn report_clipboard_image<E: std::fmt::Display>(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    image_id: &mut u32,
    polled: Result<Option<Vec<u8>>, E>,
) -> Result<(), SessionError> {
    match polled {
        Ok(Some(bytes)) => {
            *image_id = image_id.checked_add(1).ok_or(SessionError::MediaStopped)?;
            for (index, chunk) in bytes.chunks(65536).enumerate() {
                send_tcp_control(
                    stream,
                    ControlMessage::ClipboardImageChunk(ferryx_rd_proto::ClipboardImageChunk {
                        transfer_id: *image_id,
                        total_bytes: bytes.len() as u32,
                        offset: (index * 65536) as u32,
                        png_bytes: chunk.to_vec(),
                    }),
                )?;
            }
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => {
            tracing::debug!(%error, "clipboard image poll unavailable");
            Ok(())
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
enum ProbeRequest {
    Displays(u64),
    #[cfg(target_os = "linux")]
    ClipboardText,
    #[cfg(target_os = "linux")]
    ClipboardImage,
    #[cfg(target_os = "linux")]
    ApplyText(String),
    #[cfg(target_os = "linux")]
    ApplyImage(Vec<u8>),
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
enum ProbeResult {
    /// The request generation and the topology it observed.
    Displays(u64, Vec<HostDisplay>),
    #[cfg(target_os = "linux")]
    ClipboardText(Result<Option<String>, crate::clipboard_linux::ClipboardError>),
    #[cfg(target_os = "linux")]
    ClipboardImage(Result<Option<Vec<u8>>, crate::clipboard_linux::ClipboardError>),
}

/// One connection's slow host probes: display enumeration (`hyprctl`, DXGI)
/// and the Linux clipboard's `wl-paste`/`xclip`/`wl-copy` subprocesses, kept
/// off the thread that drains input. Requests run in order, so a remote
/// clipboard write is never reordered with a local poll. At most one probe of
/// each kind is in flight. The thread exits once the connection drops this.
#[cfg(any(target_os = "linux", target_os = "windows"))]
struct ProbeWorker {
    requests: mpsc::Sender<ProbeRequest>,
    results: Receiver<ProbeResult>,
    generation: u64,
    displays_pending: Option<u64>,
    #[cfg(target_os = "linux")]
    text_pending: bool,
    #[cfg(target_os = "linux")]
    image_pending: bool,
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
impl ProbeWorker {
    fn spawn(
        displays: impl Fn() -> Vec<HostDisplay> + Send + 'static,
        #[cfg(target_os = "linux")] mut clipboard: Option<crate::clipboard_linux::LinuxClipboard>,
    ) -> Result<Self, SessionError> {
        let (requests, request_rx) = mpsc::channel::<ProbeRequest>();
        let (result_tx, results) = mpsc::channel();
        thread::Builder::new()
            .name("ferryx-rd-probe".into())
            .spawn(move || {
                for request in request_rx {
                    let result = match request {
                        ProbeRequest::Displays(generation) => {
                            ProbeResult::Displays(generation, displays())
                        }
                        #[cfg(target_os = "linux")]
                        ProbeRequest::ClipboardText => ProbeResult::ClipboardText(
                            clipboard
                                .as_mut()
                                .map_or(Ok(None), |clipboard| clipboard.poll(Instant::now())),
                        ),
                        #[cfg(target_os = "linux")]
                        ProbeRequest::ClipboardImage => ProbeResult::ClipboardImage(
                            clipboard
                                .as_mut()
                                .map_or(Ok(None), |clipboard| clipboard.poll_image()),
                        ),
                        #[cfg(target_os = "linux")]
                        ProbeRequest::ApplyText(text) => {
                            if let Some(clipboard) = clipboard.as_mut() {
                                if let Err(error) =
                                    clipboard.apply_remote_text(&text, Instant::now())
                                {
                                    warn!(%error, "failed to apply remote clipboard text");
                                }
                            }
                            continue;
                        }
                        #[cfg(target_os = "linux")]
                        ProbeRequest::ApplyImage(bytes) => {
                            if let Some(clipboard) = clipboard.as_mut() {
                                if let Err(error) = clipboard.apply_remote_image(&bytes) {
                                    warn!(%error, "remote image clipboard failed");
                                }
                            }
                            continue;
                        }
                    };
                    if result_tx.send(result).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            results,
            generation: 0,
            displays_pending: None,
            #[cfg(target_os = "linux")]
            text_pending: false,
            #[cfg(target_os = "linux")]
            image_pending: false,
        })
    }

    fn request(&self, request: ProbeRequest) -> Result<(), SessionError> {
        self.requests
            .send(request)
            .map_err(|_| SessionError::Io(io::Error::other("host probe worker stopped")))
    }

    fn request_displays(&mut self) -> Result<(), SessionError> {
        if self.displays_pending.is_some() {
            return Ok(());
        }
        self.generation += 1;
        self.displays_pending = Some(self.generation);
        self.request(ProbeRequest::Displays(self.generation))
    }

    /// Ignores the in-flight display probe: the caller just read a newer topology.
    fn discard_displays(&mut self) {
        self.displays_pending = None;
    }

    #[cfg(target_os = "linux")]
    fn request_clipboard_text(&mut self) -> Result<(), SessionError> {
        if self.text_pending {
            return Ok(());
        }
        self.text_pending = true;
        self.request(ProbeRequest::ClipboardText)
    }

    #[cfg(target_os = "linux")]
    fn request_clipboard_image(&mut self) -> Result<(), SessionError> {
        if self.image_pending {
            return Ok(());
        }
        self.image_pending = true;
        self.request(ProbeRequest::ClipboardImage)
    }

    #[cfg(target_os = "linux")]
    fn apply_clipboard_text(&self, text: String) -> Result<(), SessionError> {
        self.request(ProbeRequest::ApplyText(text))
    }

    #[cfg(target_os = "linux")]
    fn apply_clipboard_image(&self, bytes: Vec<u8>) -> Result<(), SessionError> {
        self.request(ProbeRequest::ApplyImage(bytes))
    }

    /// The next finished probe, skipping display answers that were discarded.
    fn try_result(&mut self) -> Option<ProbeResult> {
        loop {
            let result = self.results.try_recv().ok()?;
            match &result {
                ProbeResult::Displays(generation, _) => {
                    if self.displays_pending != Some(*generation) {
                        continue;
                    }
                    self.displays_pending = None;
                }
                #[cfg(target_os = "linux")]
                ProbeResult::ClipboardText(_) => self.text_pending = false,
                #[cfg(target_os = "linux")]
                ProbeResult::ClipboardImage(_) => self.image_pending = false,
            }
            return Some(result);
        }
    }
}

fn send_pairing_reject(
    stream: &mut ferryx_rd_net::TlsPskStream<TcpStream>,
    reason: PairingRejectReason,
) -> Result<(), SessionError> {
    send_tcp_packet(
        stream,
        PacketType::PairingReject,
        &PairingReject { reason }.encode()?,
    )
}

fn random_key() -> [u8; 32] {
    let mut key = [0_u8; 32];
    rand::rng().fill_bytes(&mut key);
    key
}

fn unix_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn unix_ms_u32() -> u32 {
    unix_ms_u64() as u32
}

fn monotonic_us(origin: Instant, value: Instant) -> u64 {
    value
        .checked_duration_since(origin)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_rd_proto::{AudioFragment, FrameChunk, StreamCodecPreference, StreamOptionsRequest};

    /// Off macOS the sender's frame backlog is the media queue depth at 60 fps and
    /// grows with the frame rate, so a frame paced over half the send deadline
    /// never overflows it into a forced IDR.
    #[test]
    fn queued_video_limit_covers_the_pacing_window() {
        if cfg!(target_os = "macos") {
            assert_eq!(queued_video_limit(60), 16);
            return;
        }
        assert_eq!(queued_video_limit(60), 7);
        assert_eq!(queued_video_limit(1), SESSION_MEDIA_QUEUE_DEPTH);
        let window = VIDEO_SEND_DEADLINE.as_secs_f64();
        for fps in [30, 60, 120, 144] {
            let arrivals = (f64::from(fps) * window).floor() as usize;
            assert!(queued_video_limit(fps) > arrivals, "{fps} fps");
        }
        assert_eq!(queued_video_limit(240), 16);
        assert_eq!(queued_video_limit(1000), 16);
    }

    mod sender_trace {
        include!("sender_trace_tests.rs");
    }
    mod sender_packetization {
        include!("sender_packetization_tests.rs");
    }

    fn peek_datagram(socket: &UdpSocket, buffer: &mut [u8]) -> (usize, SocketAddr) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match socket.peek_from(buffer) {
                Ok(result) => return result,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "datagram did not arrive within 2s"
                    );
                    thread::yield_now();
                }
                Err(error) => panic!("peek_from failed: {error}"),
            }
        }
    }

    /// Reads exactly one datagram off a loopback receiver, failing the test
    /// instead of blocking forever when the sender emitted fewer packets than
    /// expected. Both ends are loopback sockets, so the only source of a
    /// missing datagram is the sender itself.
    fn recv_datagram(socket: &UdpSocket, buffer: &mut [u8]) -> usize {
        let (size, _) = socket
            .recv_from(buffer)
            .expect("expected another sender datagram within the read timeout");
        size
    }

    /// Real sender geometry for one requested budget. Large socket buffers and a
    /// high bitrate only shorten the paced burst loop; they never change the
    /// derived chunk sizes under test.
    fn sender_with_budget(requested_budget: usize, fec: bool) -> UdpSender {
        let mut sender = UdpSender {
            budget: SenderBudget::for_udp_payload_bytes(requested_budget),
            send_capacity: 4 * 1024 * 1024,
            bitrate: 100_000_000,
            ..Default::default()
        };
        sender.recovery.enabled = fec;
        sender
    }

    /// Seeds measured loss so a frame carries FEC parity datagrams without
    /// needing a real NACK round trip.
    fn seed_loss(sender: &mut UdpSender) {
        sender.recovery.enqueue(
            ferryx_rd_proto::FrameNack {
                frame_id: 0,
                loss_permille: 200,
                rtt_ms: 5,
                missing: Vec::new(),
            },
            Instant::now(),
        );
    }

    /// The real sender packetizer must cap every video, parity and audio
    /// datagram at the QUIC tunnel budget and stay byte-exact through the
    /// production reassemblers.
    #[test]
    fn quic_tunnel_budget_caps_every_video_parity_and_audio_datagram() {
        const BUDGET: usize = QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES;
        const FRAME_BYTES: usize = 64 * 1024;
        // 48 kHz stereo f32 PCM: one 10 ms block, repeated 25 times (250 ms).
        const AUDIO_BLOCK: usize = 480 * 2 * 4;
        const AUDIO_BLOCKS: usize = 25;

        for fec in [false, true] {
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&rx, 4 * 1024 * 1024);
            rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let peer = rx.local_addr().unwrap();
            let mut cipher =
                DatagramCipher::derive(&[0x61; 32], &[0x9c; 16], Direction::HostToClient).unwrap();
            let mut decipher =
                DatagramCipher::derive(&[0x61; 32], &[0x9c; 16], Direction::HostToClient).unwrap();
            let mut sender = sender_with_budget(BUDGET, fec);
            assert_eq!(sender.budget.max_udp_payload_bytes, BUDGET);
            if fec {
                seed_loss(&mut sender);
            }
            let chunk_cap = if fec {
                sender.budget.parity_chunk_bytes
            } else {
                sender.budget.video_chunk_bytes
            };

            // When: a 64 KiB synthetic keyframe goes through the real packetizer.
            let now = Instant::now();
            let keyframe: Vec<u8> = (0..FRAME_BYTES).map(|i| (i % 251) as u8).collect();
            sender
                .send_frame(
                    &tx,
                    peer,
                    &mut cipher,
                    1920,
                    1080,
                    VideoFrame {
                        data: keyframe.clone(),
                        is_key_frame: true,
                        capture_at: now,
                        encode_started_at: now,
                        encode_completed_at: now,
                    },
                    now,
                )
                .unwrap();

            let mut frames = ferryx_rd_app::FrameAssembler::default();
            let mut buffer = vec![0; 4096];
            let mut assembled = None;
            let mut parity_datagrams = 0_usize;
            let mut video_chunks = 0_usize;
            let mut largest = 0_usize;
            loop {
                let size = recv_datagram(&rx, &mut buffer);
                largest = largest.max(size);
                assert!(size > 0, "fec={fec}: sender emitted an empty datagram");
                assert!(
                    size <= BUDGET,
                    "fec={fec}: {size}-byte datagram exceeds the {BUDGET}-byte budget"
                );
                let (header, payload) = decipher.open_datagram(&buffer[..size]).unwrap();
                match header.packet_type {
                    PacketType::FrameHeader => {
                        frames
                            .push_header(
                                FrameHeader::decode(&payload).unwrap(),
                                header.timestamp_ms,
                                now,
                            )
                            .unwrap();
                    }
                    PacketType::FrameChunk => {
                        video_chunks += 1;
                        let chunk = FrameChunk::decode(&payload).unwrap();
                        assert!(
                            chunk.data.len() <= chunk_cap,
                            "fec={fec}: video chunk {} exceeds the derived cap {chunk_cap}",
                            chunk.data.len()
                        );
                        if let Some(frame) = frames.push_chunk(chunk, now).unwrap() {
                            assembled = Some(frame);
                        }
                    }
                    PacketType::FrameParity => {
                        parity_datagrams += 1;
                        let parity = ferryx_rd_proto::FrameParity::decode(&payload).unwrap();
                        assert!(
                            parity.data.len() <= chunk_cap,
                            "fec={fec}: parity {} exceeds the derived cap {chunk_cap}",
                            parity.data.len()
                        );
                    }
                    PacketType::Ping => break,
                    other => panic!("fec={fec}: unexpected {other:?}"),
                }
            }

            // Then: every datagram fit, the frame reassembled exactly, and the
            // packetizer actually filled the budget instead of emitting stubs.
            assert_eq!(
                assembled.expect("keyframe must reassemble").data,
                keyframe,
                "fec={fec}: reassembled keyframe differs from the original bytes"
            );
            assert!(video_chunks > 1, "fec={fec}: keyframe must span chunks");
            assert_eq!(parity_datagrams > 0, fec, "fec={fec}: parity presence");
            assert!(
                largest > BUDGET / 2,
                "fec={fec}: largest datagram {largest} suggests the sender ignored the budget"
            );

            // When: a 48 kHz PCM audio burst follows on the same session.
            let mut audio = ferryx_rd_app::AudioFragmentReassembler::default();
            let mut audio_datagrams = 0_usize;
            for block in 0..AUDIO_BLOCKS {
                let pcm: Vec<u8> = (0..AUDIO_BLOCK)
                    .map(|i| ((i + block * 7) % 256) as u8)
                    .collect();
                sender.send_audio(&tx, peer, &mut cipher, &pcm).unwrap();
                let mut reassembled = None;
                while reassembled.is_none() {
                    let size = recv_datagram(&rx, &mut buffer);
                    largest = largest.max(size);
                    assert!(
                        size <= BUDGET,
                        "fec={fec}: {size}-byte audio datagram exceeds the {BUDGET}-byte budget"
                    );
                    let (header, payload) = decipher.open_datagram(&buffer[..size]).unwrap();
                    assert_eq!(header.packet_type, PacketType::AudioFrame);
                    audio_datagrams += 1;
                    let fragment = AudioFragment::decode(&payload).unwrap();
                    assert!(
                        fragment.data.len() <= sender.budget.audio_fragment_bytes,
                        "fec={fec}: audio fragment {} exceeds the derived cap {}",
                        fragment.data.len(),
                        sender.budget.audio_fragment_bytes
                    );
                    reassembled = audio.push(fragment);
                }
                assert_eq!(
                    reassembled.unwrap(),
                    pcm,
                    "fec={fec}: audio block {block} must reassemble losslessly"
                );
            }
            assert!(
                audio_datagrams > AUDIO_BLOCKS,
                "fec={fec}: audio blocks must fragment, got {audio_datagrams} datagrams"
            );
            assert!(largest <= BUDGET);
        }
    }

    /// The real 48 kHz Opus encoder path must also stay inside the QUIC tunnel
    /// budget and reassemble into decodable 10 ms packets.
    #[test]
    fn quic_tunnel_budget_caps_opus_audio_burst() {
        const BUDGET: usize = QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES;
        // Four 10 ms blocks at 48 kHz stereo f32 -> four Opus packets.
        const OPUS_BLOCKS: usize = 4;
        const OPUS_PCM: usize = 480 * 2 * 4 * OPUS_BLOCKS;

        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let peer = rx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[0x3b; 32], &[0x7e; 16], Direction::HostToClient).unwrap();
        let mut decipher =
            DatagramCipher::derive(&[0x3b; 32], &[0x7e; 16], Direction::HostToClient).unwrap();
        let mut sender = sender_with_budget(BUDGET, false);
        sender.audio_opus_enabled = true;

        // A 440 Hz tone keeps the encoder producing real packets.
        let samples: Vec<f32> = (0..OPUS_PCM / 8)
            .flat_map(|i| {
                let value = (i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.3;
                [value, value]
            })
            .collect();
        let pcm: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        assert_eq!(pcm.len(), OPUS_PCM);
        sender.send_audio(&tx, peer, &mut cipher, &pcm).unwrap();

        let mut audio = ferryx_rd_app::AudioFragmentReassembler::default();
        let mut buffer = vec![0; 4096];
        let mut decoder = opus::Decoder::new(48_000, opus::Channels::Stereo).unwrap();
        let mut decoded_blocks = 0_usize;
        while decoded_blocks < OPUS_BLOCKS {
            let size = recv_datagram(&rx, &mut buffer);
            assert!(
                size <= BUDGET,
                "{size}-byte Opus datagram exceeds the {BUDGET}-byte budget"
            );
            let (header, payload) = decipher.open_datagram(&buffer[..size]).unwrap();
            assert_eq!(header.packet_type, PacketType::AudioFrame);
            let fragment = AudioFragment::decode(&payload).unwrap();
            assert!(
                fragment.data.len() <= sender.budget.audio_fragment_bytes,
                "Opus fragment {} exceeds the derived cap {}",
                fragment.data.len(),
                sender.budget.audio_fragment_bytes
            );
            let Some(mut reassembled) = audio.push(fragment) else {
                continue;
            };
            assert_eq!(reassembled.first(), Some(&1), "AUDIO_OPUS marker");
            reassembled.remove(0);
            let mut decoded = [0.0_f32; 960];
            assert_eq!(
                decoder
                    .decode_float(&reassembled, &mut decoded, false)
                    .unwrap(),
                480,
                "each Opus packet must carry one 10 ms 48 kHz block"
            );
            decoded_blocks += 1;
        }
        assert_eq!(decoded_blocks, OPUS_BLOCKS);
    }

    /// Out-of-range budgets must clamp into `[512, 1400]` and still packetize
    /// to completion: no panic, no zero-length chunking, no unbounded loop.
    #[test]
    fn extreme_payload_budgets_clamp_and_packetize_without_panic() {
        for requested in [0_usize, 100, 99_999] {
            let clamped = requested.clamp(MIN_MAX_UDP_PAYLOAD_BYTES, MAX_MAX_UDP_PAYLOAD_BYTES);
            let budget = SenderBudget::for_udp_payload_bytes(requested);
            assert_eq!(budget.max_udp_payload_bytes, clamped);
            assert!(budget.max_udp_payload_bytes >= MIN_MAX_UDP_PAYLOAD_BYTES);
            assert!(budget.max_udp_payload_bytes <= MAX_MAX_UDP_PAYLOAD_BYTES);
            // Zero-sized chunks would make `div_ceil` divide by zero and loop
            // forever; every derived size must be positive and in-protocol.
            assert!(budget.video_chunk_bytes > 0);
            assert!(budget.parity_chunk_bytes > 0);
            assert!(budget.audio_fragment_bytes > 0);
            assert!(budget.video_chunk_bytes <= MAX_VIDEO_CHUNK_BYTES);
            assert!(budget.parity_chunk_bytes <= MAX_VIDEO_CHUNK_BYTES);
            assert!(budget.audio_fragment_bytes <= MAX_AUDIO_FRAGMENT_BYTES);
            assert!(
                budget.max_plaintext_payload
                    >= budget.parity_chunk_bytes + ferryx_rd_proto::FrameParity::HEADER_SIZE
            );
            assert!(
                budget.max_plaintext_payload
                    >= budget.audio_fragment_bytes + AudioFragmentHeader::SIZE
            );

            // The config helper clamps identically to the packetizer geometry.
            let directory = tempfile::tempdir().unwrap();
            let (consent, _rx) = mpsc::channel();
            let mut config = test_config(
                PairingStore::new(directory.path().join("keys.json")),
                consent,
            );
            config.max_udp_payload_bytes = requested;
            assert_eq!(config.effective_max_udp_payload_bytes(), clamped);

            // Packetize on a worker thread so a non-terminating burst loop fails
            // the test instead of hanging the suite.
            let (done, finished) = mpsc::channel();
            let worker = thread::spawn(move || -> usize {
                let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
                let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
                let _ = rustix::net::sockopt::set_socket_recv_buffer_size(&rx, 4 * 1024 * 1024);
                rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let peer = rx.local_addr().unwrap();
                let mut cipher =
                    DatagramCipher::derive(&[0x17; 32], &[0x2a; 16], Direction::HostToClient)
                        .unwrap();
                let mut decipher =
                    DatagramCipher::derive(&[0x17; 32], &[0x2a; 16], Direction::HostToClient)
                        .unwrap();
                let mut sender = sender_with_budget(requested, true);
                seed_loss(&mut sender);
                let now = Instant::now();
                sender
                    .send_frame(
                        &tx,
                        peer,
                        &mut cipher,
                        64,
                        64,
                        VideoFrame {
                            data: vec![0x5a; 4096],
                            is_key_frame: true,
                            capture_at: now,
                            encode_started_at: now,
                            encode_completed_at: now,
                        },
                        now,
                    )
                    .unwrap();
                let audio_payload = vec![0x24; 8192];
                sender
                    .send_audio(&tx, peer, &mut cipher, &audio_payload)
                    .unwrap();

                let mut buffer = vec![0; 4096];
                let mut largest = 0_usize;
                loop {
                    let size = recv_datagram(&rx, &mut buffer);
                    largest = largest.max(size);
                    let (header, _) = decipher.open_datagram(&buffer[..size]).unwrap();
                    if header.packet_type == PacketType::Ping {
                        break;
                    }
                }
                let mut audio = ferryx_rd_app::AudioFragmentReassembler::default();
                let mut reassembled = None;
                while reassembled.is_none() {
                    let size = recv_datagram(&rx, &mut buffer);
                    largest = largest.max(size);
                    let (header, payload) = decipher.open_datagram(&buffer[..size]).unwrap();
                    assert_eq!(header.packet_type, PacketType::AudioFrame);
                    reassembled = audio.push(AudioFragment::decode(&payload).unwrap());
                }
                assert_eq!(reassembled.unwrap(), audio_payload);
                done.send(largest).unwrap();
                largest
            });
            let largest = match finished.recv_timeout(Duration::from_secs(20)) {
                Ok(largest) => {
                    worker
                        .join()
                        .expect("packetizer worker must not panic for any accepted budget");
                    largest
                }
                // A panicking worker drops its sender, so the channel closes
                // and the join surfaces the worker's own failure message.
                Err(mpsc::RecvTimeoutError::Disconnected) => match worker.join() {
                    Err(payload) => std::panic::resume_unwind(payload),
                    Ok(_) => panic!(
                        "packetizer worker exited without reporting for requested budget {requested}"
                    ),
                },
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "packetization did not terminate for requested budget {requested}"
                ),
            };
            assert!(
                largest <= clamped,
                "requested {requested}: {largest}-byte datagram exceeds clamped {clamped}"
            );
        }
    }

    #[test]
    fn capture_failure_labels_preserve_secure_desktop_recovery() {
        use crate::windows_session::{capture_recovery, CaptureFailure, CaptureRecovery};

        for (label, expected) in [
            ("access_lost", CaptureFailure::AccessLost),
            ("access_denied", CaptureFailure::AccessDenied),
            ("refresh_failure", CaptureFailure::RefreshFailure),
            ("capture", CaptureFailure::Other),
            ("", CaptureFailure::Other),
            ("ACCESS_DENIED", CaptureFailure::Other),
        ] {
            assert_eq!(capture_failure_from_label(label), expected);
        }
        for consecutive in [0, 10_000, u32::MAX] {
            assert!(matches!(
                capture_recovery(capture_failure_from_label("access_denied"), consecutive),
                CaptureRecovery::Reacquire(_)
            ));
        }
    }

    #[test]
    fn service_pairing_store_uses_machine_wide_path() {
        let program_data = "C:/ProgramData";
        let path = PairingStore::service_default_path(program_data);
        assert_eq!(
            path,
            crate::windows_session::service_store_path(program_data)
        );
        assert_eq!(
            path,
            PathBuf::from(program_data)
                .join("MahoRD")
                .join("host-authorizations.json")
        );
    }

    #[test]
    fn bind_synthetic_does_not_start_mdns_advertisement() {
        let directory = tempdir().unwrap();
        let (consent, _) = mpsc::channel();
        let mut config = test_config(
            PairingStore::new(directory.path().join("keys.json")),
            consent,
        );
        config.tcp_addr = "127.0.0.1:0".parse().unwrap();
        config.udp_addr = "127.0.0.1:0".parse().unwrap();
        let server = HostServer::bind_synthetic(config, 1).unwrap();
        assert!(!server.is_advertising());
    }

    #[test]
    fn bind_with_advertising_fallback_keeps_host_usable() {
        let directory = tempdir().unwrap();
        let (consent, _) = mpsc::channel();
        let mut config = test_config(
            PairingStore::new(directory.path().join("keys.json")),
            consent,
        );
        config.tcp_addr = "127.0.0.1:0".parse().unwrap();
        config.udp_addr = "127.0.0.1:0".parse().unwrap();
        let source = Arc::new(SyntheticMediaSource {
            frame_count: 1,
            restart_starts: Arc::default(),
        });
        let server = HostServer::bind_with_media_advertising(config, source, true).unwrap();
        assert!(server.tcp_addr().is_ok());
        assert!(server.udp_addr().is_ok());
    }

    #[test]
    fn default_audio_capture_is_shared_by_every_platform_constructor() {
        // macOS, Windows and Linux constructors all read this one constant, so the
        // parity claim holds on any build host, with or without a display.
        let default_capture_audio: bool = DEFAULT_HOST_CAPTURE_AUDIO;
        assert!(
            default_capture_audio,
            "every platform constructor must default to capturing audio"
        );
    }

    #[test]
    fn audio_permission_follows_capture_audio_including_no_audio_override() {
        let directory = tempdir().unwrap();
        let (consent, _) = mpsc::channel();
        let mut config = test_config(
            PairingStore::new(directory.path().join("keys.json")),
            consent,
        );
        // Default constructors leave capture on, so audio is advertised to the guest.
        config.capture_audio = DEFAULT_HOST_CAPTURE_AUDIO;
        let server = HostServer::bind_synthetic(config, 1).unwrap();
        assert!(
            server
                .permission_ceiling(host_guest_capabilities(), false)
                .audio,
            "default hosts must advertise audio"
        );

        let (consent, _) = mpsc::channel();
        let mut config = test_config(
            PairingStore::new(directory.path().join("keys-2.json")),
            consent,
        );
        // Mirrors the standalone CLI: `config.capture_audio = !cli.no_audio;`
        config.capture_audio = false;
        let server = HostServer::bind_synthetic(config, 1).unwrap();
        assert!(
            !server
                .permission_ceiling(host_guest_capabilities(), false)
                .audio,
            "--no-audio must not advertise audio to the guest"
        );
    }

    #[test]
    fn audio_unavailable_does_not_stop_video_handoff() {
        // Windows and Linux spawn audio as a non-critical worker that returns when
        // the recorder cannot be opened; video must keep flowing afterwards.
        let mut workers = native_pipeline::Workers::<u32>::new();
        workers
            .spawn("audio-unavailable", false, |_handoff| {})
            .unwrap();
        let (published, published_rx) = mpsc::channel();
        workers
            .spawn("video", false, move |handoff| {
                published.send(handoff.publish(11)).unwrap();
            })
            .unwrap();
        workers.handoff.activate();
        assert!(published_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        assert!(!workers.handoff.is_stopped());
        assert_eq!(workers.handoff.next().unwrap().frame, Some(11));
        workers.stop();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reported_audio_failure_is_retryable_not_a_media_stop() {
        let handoff = native_pipeline::Handoff::<u32>::new();
        handoff.activate();
        handoff.report_audio_unavailable("recorder open failed".into());
        assert!(!handoff.is_stopped());
        assert!(handoff.publish(3));
        assert_eq!(
            handoff.take_audio_error().as_deref(),
            Some("recorder open failed")
        );
        assert_eq!(handoff.take_audio_error(), None);
        assert_eq!(handoff.next().unwrap().frame, Some(3));
        handoff.stop();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn input_dispatch_is_ordered_bounded_and_independent_of_ack_drain() {
        let worker = InputDispatch::start(|| Ok(InputInjector::new(100.0, 100.0))).unwrap();
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        worker
            .dispatch(move |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let order = Arc::new(Mutex::new(Vec::new()));
        for index in 0..256 {
            let order = order.clone();
            worker
                .dispatch(move |_| order.lock().unwrap().push(index))
                .unwrap();
        }
        let release = thread::spawn(move || {
            // The exact queue-full condition is established above; releasing the
            // worker makes capacity available without a timing-based sleep.
            release_tx.send(()).unwrap();
        });
        worker.dispatch(|_| {}).unwrap();
        release.join().unwrap();
        worker.stop();
        assert_eq!(*order.lock().unwrap(), (0..256).collect::<Vec<_>>());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn udp_motion_authentication_routes_and_dispatch_barrier_order() {
        let directory = tempdir().unwrap();
        let (consent, _) = mpsc::channel();
        let mut config = test_config(
            PairingStore::new(directory.path().join("keys.json")),
            consent,
        );
        config.tcp_addr = "127.0.0.1:0".parse().unwrap();
        config.udp_addr = "127.0.0.1:0".parse().unwrap();
        let server = HostServer::bind_synthetic(config, 1).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = client.local_addr().unwrap();
        server.udp_recovery.lock().unwrap().register(peer);
        let mut send = DatagramCipher::derive(&[8; 32], &[9; 16], Direction::ClientToHost).unwrap();
        let mut receive =
            DatagramCipher::derive(&[8; 32], &[9; 16], Direction::ClientToHost).unwrap();
        let worker = InputDispatch::start(|| Ok(InputInjector::new(100.0, 100.0))).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        worker
            .dispatch(move |_| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            })
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut journal = ferryx_rd_proto::InputJournal::default();
        let mut order = ferryx_rd_proto::InputOrder::default();
        let mut motion = InputEvent::decode(&[0; InputEvent::SIZE]).unwrap();
        motion.x = 0.25;
        let batch = journal.append(&[motion]);
        let packet = send
            .seal_datagram(
                &PacketHeader::new(PacketType::InputBatch, 1, 0, 0),
                &batch.encode().unwrap(),
            )
            .unwrap();
        client.send_to(&packet, server.udp_addr().unwrap()).unwrap();
        // Exact kernel readiness, no sleep or scheduling assumption.
        let mut peek = [0; 2048];
        server.udp_socket.set_nonblocking(false).unwrap();
        server
            .udp_socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        peek_datagram(&server.udp_socket, &mut peek);
        server.udp_socket.set_nonblocking(true).unwrap();
        let permissions = GuestPermissions {
            mouse: true,
            keyboard: true,
            gamepad: false,
            clipboard: false,
            audio: false,
        };
        server
            .receive_udp_datagrams(
                peer,
                &mut receive,
                None,
                Some(udp_input::UdpInputSink {
                    order: &mut order,
                    input: &worker,
                    echo: false,
                    permissions,
                }),
                None,
                None,
            )
            .unwrap();
        // Reliable barrier recovers a later lost move before the button job.
        motion.x = 0.75;
        journal.append(&[motion]);
        for event in order.accept(&journal.checkpoint(), true) {
            worker.inject(2, event).unwrap();
        }
        worker.dispatch(|_| {}).unwrap();
        let queue = worker.queue.0.lock().unwrap();
        assert_eq!(queue.pending.len(), 2);
        let QueuedInput::Event(_, latest) = queue.pending.front().unwrap() else {
            panic!("motion must precede discrete job");
        };
        assert_eq!(latest.x, 0.75);
        assert!(matches!(queue.pending.back(), Some(QueuedInput::Job(_))));
        drop(queue);
        release_tx.send(()).unwrap();
        worker.stop();
    }

    #[test]
    fn motion_coalesces_without_crossing_discrete_barriers() {
        let mut queue = InputQueue::default();
        let mut event = InputEvent::decode(&[0; InputEvent::SIZE]).unwrap();
        event.event_type = ferryx_rd_proto::InputEventType::MouseMove;
        queue.pending.push_back(QueuedInput::Event(1, event));
        for sequence in 2..10_000 {
            event.x = sequence as f32;
            assert!(queue.coalesce(sequence, &event));
        }
        assert_eq!(queue.pending.len(), 1);
        let QueuedInput::Event(sequence, latest) = queue.pending.pop_front().unwrap() else {
            panic!("motion")
        };
        assert_eq!(sequence, 9_999);
        assert_eq!(latest.x, 9_999.0);
        event.event_type = ferryx_rd_proto::InputEventType::RelativeMove;
        event.scroll_dx = 2.0;
        event.scroll_dy = -3.0;
        queue.pending.push_back(QueuedInput::Event(1, event));
        assert!(queue.coalesce(2, &event));
        let QueuedInput::Event(_, summed) = queue.pending.front().unwrap() else {
            panic!("motion")
        };
        assert_eq!((summed.scroll_dx, summed.scroll_dy), (4.0, -6.0));
        queue.pending.push_back(QueuedInput::Job(Box::new(|_| {})));
        assert!(!queue.coalesce(3, &event));
    }

    #[test]
    fn successful_motion_has_no_ack_but_errors_and_keys_do() {
        let mut event = InputEvent::decode(&[0; InputEvent::SIZE]).unwrap();
        for kind in [
            ferryx_rd_proto::InputEventType::MouseMove,
            ferryx_rd_proto::InputEventType::RelativeMove,
        ] {
            event.event_type = kind;
            assert!(input_ack(7, &event, true).is_none());
            assert_eq!(input_ack(7, &event, false).unwrap().error_code, 1);
        }
        event.event_type = ferryx_rd_proto::InputEventType::KeyUp;
        assert!(input_ack(7, &event, true).unwrap().success);
    }

    #[test]
    fn client_request_rejected_by_budget_is_retried_until_a_keyframe_is_sent() {
        struct Recovery(Arc<AtomicUsize>);
        impl MediaHandle for Recovery {
            fn force_key_frame(&self) -> Result<(), SessionError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn update_bitrate(&self, _: u32) -> Result<(), SessionError> {
                Ok(())
            }
            fn stop(&mut self) {}
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let pipeline: PipelineSlot =
            Arc::new(Mutex::new(Some(Box::new(Recovery(requests.clone())))));
        let limiter = Arc::new(crate::idr::ForcedIdrLimiter::default());
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer = tx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let mut sender = UdpSender {
            idr_limiter: Arc::clone(&limiter),
            ..Default::default()
        };
        let now = Instant::now();
        // The host's own recovery IDR spends the shared budget and is sent.
        assert!(request_forced_idr(&limiter, &pipeline, now).unwrap());
        let key = |at: Instant| VideoFrame {
            data: vec![1],
            is_key_frame: true,
            capture_at: at,
            encode_started_at: at,
            encode_completed_at: Instant::now(),
        };
        sender
            .send_frame(&tx, peer, &mut cipher, 1, 1, key(now), now)
            .unwrap();
        // The client lost that keyframe and asks again inside the budget window.
        assert!(!request_forced_idr(&limiter, &pipeline, now + Duration::from_millis(40)).unwrap());
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // The sender owes it a keyframe: nothing more inside the window, one once it opens.
        sender.request_recovery(&pipeline, now + Duration::from_millis(100));
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        sender.request_recovery(&pipeline, now + IDR_RETRY_INTERVAL);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(sender.needs_keyframe);
        // Sending the answering keyframe settles the debt; no further requests.
        let later = now + IDR_RETRY_INTERVAL;
        sender
            .send_frame(&tx, peer, &mut cipher, 1, 1, key(later), later)
            .unwrap();
        assert!(!sender.needs_keyframe);
        assert!(!limiter.owed());
        sender.request_recovery(&pipeline, now + IDR_RETRY_INTERVAL * 3);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn client_and_transport_idrs_share_session_limiter() {
        struct Recovery(Arc<AtomicUsize>);
        impl MediaHandle for Recovery {
            fn force_key_frame(&self) -> Result<(), SessionError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn update_bitrate(&self, _: u32) -> Result<(), SessionError> {
                Ok(())
            }
            fn stop(&mut self) {}
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let pipeline: PipelineSlot =
            Arc::new(Mutex::new(Some(Box::new(Recovery(requests.clone())))));
        let limiter = Arc::new(crate::idr::ForcedIdrLimiter::default());
        let mut sender = UdpSender {
            idr_limiter: Arc::clone(&limiter),
            needs_keyframe: true,
            ..Default::default()
        };
        let now = Instant::now();
        assert!(request_forced_idr(&limiter, &pipeline, now).unwrap());
        sender.request_recovery(&pipeline, now);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        sender.request_recovery(&pipeline, now + IDR_RETRY_INTERVAL);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert!(!request_forced_idr(&limiter, &pipeline, now + IDR_RETRY_INTERVAL).unwrap());
        // Startup/restart requests intentionally bypass the reactive budget.
        pipeline
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .force_key_frame()
            .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 3);
        assert!(!request_forced_idr(&limiter, &pipeline, now + IDR_RETRY_INTERVAL).unwrap());
    }

    #[test]
    fn transport_deadline_precedes_packetization_and_recovers_once() {
        struct Recovery(Arc<AtomicUsize>);
        impl MediaHandle for Recovery {
            fn force_key_frame(&self) -> Result<(), SessionError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn update_bitrate(&self, _: u32) -> Result<(), SessionError> {
                Ok(())
            }
            fn stop(&mut self) {}
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let pipeline: PipelineSlot =
            Arc::new(Mutex::new(Some(Box::new(Recovery(requests.clone())))));
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut sender = UdpSender::default();
        let mut cipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let old = Instant::now() - VIDEO_SEND_DEADLINE;
        let frame = VideoFrame {
            data: vec![1],
            is_key_frame: false,
            capture_at: old,
            encode_started_at: old,
            encode_completed_at: old,
        };
        assert!(sender
            .send_frame(&tx, tx.local_addr().unwrap(), &mut cipher, 1, 1, frame, old)
            .is_err());
        assert_eq!(sender.sequence, 0);
        sender.invalidate_reference(&pipeline);
        sender.invalidate_reference(&pipeline);
        assert!(sender.needs_keyframe);
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // A recovery IDR can still fail at the socket. Losing that IDR must
        // not latch recovery permanently: another request follows the limiter.
        sender.pending = Some(PendingVideo {
            data: PendingFrameData::Owned(vec![1]),
            is_key_frame: true,
            capture_at: old,
            encode_started_at: old,
            encode_completed_at: old,
            index: 0,
            chunk_size: SENDER_MAX_VIDEO_CHUNK_BYTES,
            parity: VecDeque::new(),
            frame_id: 1,
            session_origin: old,
            next_at: old,
        });
        sender.invalidate_reference(&pipeline);
        let retry_at = sender.last_idr_request.unwrap() + IDR_RETRY_INTERVAL;
        sender.request_recovery(&pipeline, retry_at);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let fresh = VideoFrame {
            data: vec![1],
            is_key_frame: false,
            capture_at: old - Duration::from_secs(1),
            encode_started_at: old,
            encode_completed_at: Instant::now(),
        };
        sender
            .send_frame(&tx, tx.local_addr().unwrap(), &mut cipher, 1, 1, fresh, old)
            .unwrap();
        let recovery = VideoFrame {
            data: vec![1],
            is_key_frame: true,
            capture_at: old,
            encode_started_at: old,
            encode_completed_at: old,
        };
        sender
            .send_frame(
                &tx,
                tx.local_addr().unwrap(),
                &mut cipher,
                1,
                1,
                recovery,
                old,
            )
            .unwrap();
        assert!(!sender.needs_keyframe);
    }

    #[test]
    fn source_timestamp_matches_video_session_origin() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut cipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let mut decipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let origin = Instant::now();
        let mut sender = UdpSender {
            audio_source_time_enabled: true,
            audio_session_origin: Some(origin),
            audio_capture_at: Some(origin + Duration::from_micros(123456)),
            ..Default::default()
        };
        sender
            .send_audio(&tx, rx.local_addr().unwrap(), &mut cipher, &[0; 8])
            .unwrap();
        let mut datagram = [0; 2048];
        let size = rx.recv(&mut datagram).unwrap();
        let (_, payload) = decipher.open_datagram(&datagram[..size]).unwrap();
        let fragment = AudioFragment::decode(&payload).unwrap();
        let (time, pcm) = ferryx_rd_proto::split_audio_source_time(
            &fragment.data,
            Capabilities::AUDIO_SOURCE_TIME,
        )
        .unwrap();
        assert_eq!(time, Some(123456));
        assert_eq!(pcm, &[0; 8]);
    }

    #[test]
    fn negotiated_opus_and_legacy_pcm_use_distinct_payloads() {
        for opus in [false, true] {
            let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
            let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
            rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut cipher =
                DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
            let mut decipher =
                DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
            let mut sender = UdpSender {
                audio_opus_enabled: opus,
                ..Default::default()
            };
            let pcm = vec![0; 480 * 2 * 4];
            sender
                .send_audio(&tx, rx.local_addr().unwrap(), &mut cipher, &pcm)
                .unwrap();
            let mut datagram = [0; 2048];
            let size = rx.recv(&mut datagram).unwrap();
            let (header, payload) = decipher.open_datagram(&datagram[..size]).unwrap();
            assert_eq!(header.packet_type, PacketType::AudioFrame);
            let fragment = AudioFragment::decode(&payload).unwrap();
            if opus {
                assert_eq!(fragment.data[0], 1);
                assert_eq!(fragment.header.fragment_count, 1);
                assert_eq!(&fragment.data[1..], &crate::audio_opus::OPUS_SILENCE_FRAME);
            } else {
                assert_eq!(fragment.data, pcm[..SENDER_MAX_AUDIO_FRAGMENT_BYTES]);
                assert!(fragment.header.fragment_count > 1);
            }
        }
    }

    #[test]
    fn opus_silence_fast_path_preserves_frame_id_continuity_and_reuses_buffers() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer = rx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[5; 32], &[6; 16], Direction::HostToClient).unwrap();
        let mut decipher =
            DatagramCipher::derive(&[5; 32], &[6; 16], Direction::HostToClient).unwrap();
        let origin = Instant::now();
        let mut sender = UdpSender {
            audio_opus_enabled: true,
            audio_source_time_enabled: true,
            audio_session_origin: Some(origin),
            ..Default::default()
        };
        let silent_block = vec![0_u8; crate::audio_opus::OPUS_FRAME_SAMPLES * 4];
        // Prime scratch capacities on the first block, then verify zero reallocation
        // and strictly contiguous audio_frame_id across subsequent silent blocks.
        for block in 0..5_u32 {
            sender.audio_capture_at = Some(origin + Duration::from_millis(u64::from(block) * 10));
            sender
                .send_audio(&tx, peer, &mut cipher, &silent_block)
                .unwrap();
        }
        let opus_cap = sender.audio_opus_payload.capacity();
        let timed_cap = sender.audio_timed_payload.capacity();
        for block in 5..10_u32 {
            sender.audio_capture_at = Some(origin + Duration::from_millis(u64::from(block) * 10));
            sender
                .send_audio(&tx, peer, &mut cipher, &silent_block)
                .unwrap();
        }
        assert_eq!(sender.audio_opus_payload.capacity(), opus_cap);
        assert_eq!(sender.audio_timed_payload.capacity(), timed_cap);

        let mut datagram = [0_u8; 2048];
        for expected_id in 1..=10_u32 {
            let size = rx.recv(&mut datagram).unwrap();
            let (header, payload) = decipher.open_datagram(&datagram[..size]).unwrap();
            assert_eq!(header.packet_type, PacketType::AudioFrame);
            let fragment = AudioFragment::decode(&payload).unwrap();
            assert_eq!(fragment.header.frame_id, expected_id);
            let (capture_us, coded) = ferryx_rd_proto::split_audio_source_time(
                &fragment.data,
                Capabilities::AUDIO_SOURCE_TIME,
            )
            .unwrap();
            assert_eq!(capture_us, Some(u64::from(expected_id - 1) * 10_000));
            assert_eq!(coded[0], 1);
            assert_eq!(&coded[1..], &crate::audio_opus::OPUS_SILENCE_FRAME);
        }
    }

    #[test]
    fn a_frame_on_the_wire_finishes_after_its_deadline() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer = rx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let mut decipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let mut sender = UdpSender {
            incremental: true,
            send_capacity: 64 * 1024,
            bitrate: 8_000_000,
            ..Default::default()
        };
        let now = Instant::now();
        let frame = VideoFrame {
            data: vec![7; SENDER_MAX_VIDEO_CHUNK_BYTES * 20],
            is_key_frame: false,
            capture_at: now,
            encode_started_at: now,
            encode_completed_at: now,
        };
        sender
            .send_frame(&tx, peer, &mut cipher, 1, 1, frame, now)
            .unwrap();
        // The relay stalled pacing past the deadline while the frame was in flight.
        let pending = sender.pending.as_mut().unwrap();
        pending.encode_completed_at = now - VIDEO_SEND_DEADLINE * 2;
        while sender.pending.is_some() {
            sender.send_video_burst(&tx, peer, &mut cipher).unwrap();
        }
        let mut packet = [0; 1500];
        let mut chunks = 0;
        while let Ok(size) = rx.recv(&mut packet) {
            let (header, _) = decipher.open_datagram(&packet[..size]).unwrap();
            if header.packet_type == PacketType::FrameChunk {
                chunks += 1;
            }
            if chunks == 20 {
                break;
            }
        }
        assert_eq!(chunks, 20);
        assert!(!sender.needs_keyframe);
    }

    #[test]
    fn pacing_fits_a_large_frame_inside_its_deadline_at_a_low_target() {
        let sender = UdpSender {
            send_capacity: 4 * 1024 * 1024,
            bitrate: 1_500_000,
            ..Default::default()
        };
        let frame_bytes: usize = 400_000;
        let burst = sender.burst_packets() * sender.budget.max_udp_payload_bytes;
        let bursts = frame_bytes.div_ceil(burst);
        let total = sender.burst_interval(burst, frame_bytes) * bursts as u32;
        assert!(
            total <= VIDEO_SEND_DEADLINE,
            "paced {total:?} for a {frame_bytes} byte frame"
        );
        // Small frames keep the gentler encoder-target pacing.
        assert_eq!(
            sender.burst_interval(burst, 1200),
            sender.burst_interval(burst, 0)
        );
    }

    #[test]
    fn video_bursts_leave_audio_a_dispatch_opportunity() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer = rx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let mut decipher =
            DatagramCipher::derive(&[1; 32], &[2; 16], Direction::HostToClient).unwrap();
        let mut sender = UdpSender {
            incremental: true,
            send_capacity: 64 * 1024,
            bitrate: 8_000_000,
            ..Default::default()
        };
        let now = Instant::now();
        let frame = VideoFrame {
            data: vec![1; SENDER_MAX_VIDEO_CHUNK_BYTES * 20],
            is_key_frame: true,
            capture_at: now,
            encode_started_at: now,
            encode_completed_at: now,
        };
        sender
            .send_frame(&tx, peer, &mut cipher, 1, 1, frame, now)
            .unwrap();
        assert_eq!(sender.pending.as_ref().unwrap().index, 8);
        sender.send_audio(&tx, peer, &mut cipher, &[0; 8]).unwrap();
        let mut packet = [0; 1200];
        for _ in 0..9 {
            rx.recv(&mut packet).unwrap();
        }
        let size = rx.recv(&mut packet).unwrap();
        assert_eq!(
            decipher
                .open_datagram(&packet[..size])
                .unwrap()
                .0
                .packet_type,
            PacketType::AudioFrame
        );
        assert!(sender.pending.is_some());
        #[cfg(target_os = "linux")]
        {
            let buffers: Vec<_> = sender.batch.iter().map(|packet| packet.as_ptr()).collect();
            sender.send_video_burst(&tx, peer, &mut cipher).unwrap();
            assert_eq!(
                buffers,
                sender
                    .batch
                    .iter()
                    .map(|packet| packet.as_ptr())
                    .collect::<Vec<_>>()
            );
        }
        let smaller = UdpSender {
            send_capacity: 1200,
            bitrate: 100_000_000,
            ..Default::default()
        };
        assert!(smaller.burst_packets() < sender.burst_packets());
        assert!(smaller.burst_interval(1200, 0) > sender.burst_interval(1200, 0));
    }

    #[test]
    fn pacing_keeps_late_wakeups_as_bounded_credit() {
        let start = Instant::now();
        let interval = Duration::from_micros(250);
        // On time: the next burst follows the previous deadline.
        assert_eq!(paced_next(start, start, interval), start + interval);
        // A 1 ms timer tick late: the next deadline is still the previous one plus the interval,
        // so the following wakeup owes several bursts instead of losing the time.
        let late = start + Duration::from_millis(1);
        assert_eq!(paced_next(start, late, interval), start + interval);
        // A long stall repays at most PACING_CREDIT.
        let stalled = start + Duration::from_millis(50);
        assert_eq!(
            paced_next(start, stalled, interval),
            stalled - PACING_CREDIT + interval
        );
    }

    #[test]
    fn pacing_reaches_the_configured_rate_with_millisecond_wakeups() {
        // Simulates a sender whose sleeps all round up to 1 ms (Windows timer period) at
        // 60 Mbit/s with the 4x catch-up rate. The old `now + interval` rule capped the sender
        // at one burst per tick; the credit rule must deliver the paced rate.
        let sender = UdpSender {
            send_capacity: 4 * 1024 * 1024,
            bitrate: 60_000_000,
            budget: SenderBudget::for_udp_payload_bytes(QUIC_TUNNEL_MAX_UDP_PAYLOAD_BYTES),
            ..Default::default()
        };
        let burst_bytes = sender.burst_packets() * sender.budget.max_udp_payload_bytes;
        let interval = sender.burst_interval(burst_bytes, 0);
        let origin = Instant::now();
        let mut next_at = origin;
        let mut sent = 0usize;
        let tick = Duration::from_millis(1);
        for wake in 1..=100u32 {
            let now = origin + tick * wake;
            for _ in 0..MAX_BURSTS_PER_WAKE {
                if now < next_at {
                    break;
                }
                sent += burst_bytes;
                next_at = paced_next(next_at, now, interval);
            }
        }
        let achieved_bps = sent as f64 * 8.0 / 0.1;
        let paced_bps = burst_bytes as f64 * 8.0 / interval.as_secs_f64();
        let one_burst_per_tick_bps = burst_bytes as f64 * 8.0 / tick.as_secs_f64();
        assert!(
            paced_bps > one_burst_per_tick_bps * 2.0,
            "test premise: rate above the old cap"
        );
        assert!(
            achieved_bps > paced_bps * 0.95,
            "achieved {achieved_bps} of paced {paced_bps}"
        );
    }

    #[test]
    fn sender_reuses_video_packet_buffers() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer = rx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[0x31; 32], &[0x72; 16], Direction::HostToClient).unwrap();
        let mut receiver =
            DatagramCipher::derive(&[0x31; 32], &[0x72; 16], Direction::HostToClient).unwrap();
        let mut sender = UdpSender::default();
        let expected: Vec<_> = (0..MAX_VIDEO_CHUNK_BYTES + 7)
            .map(|index| (index % 251) as u8)
            .collect();
        let now = Instant::now();
        let frame = || VideoFrame {
            data: expected.clone(),
            is_key_frame: true,
            capture_at: now,
            encode_started_at: now,
            encode_completed_at: now,
        };
        sender
            .send_frame(&tx, peer, &mut cipher, 320, 180, frame(), now)
            .unwrap();
        let mut packet = [0; 65536];
        for _ in 0..4 {
            rx.recv(&mut packet).unwrap();
        }
        let input = frame();
        let (result, count) = crate::test_alloc::allocations(|| {
            sender.send_frame(&tx, peer, &mut cipher, 320, 180, input, now)
        });
        result.unwrap();
        let mut chunks = std::collections::BTreeMap::new();
        let mut sequences = std::collections::BTreeSet::new();
        let mut saw_header = false;
        let mut saw_timing = false;
        for _ in 0..4 {
            let size = rx.recv(&mut packet).unwrap();
            let (header, payload) = receiver.open_datagram(&packet[..size]).unwrap();
            sequences.insert(header.sequence);
            match header.packet_type {
                PacketType::FrameHeader => {
                    let frame = FrameHeader::decode(&payload).unwrap();
                    assert_eq!((frame.frame_id, frame.width, frame.height), (2, 320, 180));
                    assert_eq!(frame.total_chunks, 2);
                    assert_eq!(frame.total_size as usize, expected.len());
                    saw_header = true;
                }
                PacketType::FrameChunk => {
                    let chunk = FrameChunk::decode(&payload).unwrap();
                    assert_eq!(chunk.frame_id, 2);
                    chunks.insert(chunk.chunk_index, chunk.data);
                }
                PacketType::Ping => {
                    assert!(!payload.is_empty());
                    saw_timing = true;
                }
                other => panic!("unexpected packet type {other:?}"),
            }
        }
        assert!(saw_header && saw_timing);
        assert_eq!(sequences.into_iter().collect::<Vec<_>>(), [5, 6, 7, 8]);
        assert_eq!(chunks.into_values().flatten().collect::<Vec<_>>(), expected);
        eprintln!("warm two-chunk video sender allocations: {count}");
        assert!(count <= 2, "fragment and datagram buffers must be reused");
    }

    #[test]
    fn sender_reuses_audio_packet_buffers() {
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let peer = rx.local_addr().unwrap();
        let mut cipher =
            DatagramCipher::derive(&[0x41; 32], &[0x82; 16], Direction::HostToClient).unwrap();
        let mut receiver =
            DatagramCipher::derive(&[0x41; 32], &[0x82; 16], Direction::HostToClient).unwrap();
        let mut sender = UdpSender::default();
        let expected = vec![0x29; MAX_AUDIO_FRAGMENT_BYTES + 9];
        sender
            .send_audio(&tx, peer, &mut cipher, &expected)
            .unwrap();
        let mut packet = [0; 65536];
        for _ in 0..2 {
            rx.recv(&mut packet).unwrap();
        }
        let (result, count) =
            crate::test_alloc::allocations(|| sender.send_audio(&tx, peer, &mut cipher, &expected));
        result.unwrap();
        let mut chunks = std::collections::BTreeMap::new();
        for _ in 0..2 {
            let size = rx.recv(&mut packet).unwrap();
            let (header, payload) = receiver.open_datagram(&packet[..size]).unwrap();
            assert_eq!(header.packet_type, PacketType::AudioFrame);
            let fragment = AudioFragment::decode(&payload).unwrap();
            assert_eq!(fragment.header.frame_id, 2);
            assert_eq!(fragment.header.fragment_count, 2);
            chunks.insert(fragment.header.fragment_index, fragment.data);
        }
        assert_eq!(chunks.into_values().flatten().collect::<Vec<_>>(), expected);
        let sequence = sender.sequence;
        sender.send_audio(&tx, peer, &mut cipher, &[]).unwrap();
        assert_eq!(sender.sequence, sequence);
        assert_eq!(sender.audio_frame_id, 2);
        eprintln!("warm two-fragment audio sender allocations: {count}");
        assert_eq!(
            count, 0,
            "audio fragment and datagram buffers must be reused"
        );
    }

    #[test]
    fn bootstrap_kdf_runs_once_per_unchanged_pairing_window() {
        let directory = tempdir().unwrap();
        let (consent, _) = mpsc::channel();
        let config = test_config(
            PairingStore::new(directory.path().join("keys.json")),
            consent,
        );
        BOOTSTRAP_DERIVATIONS.with(|count| count.set(0));
        let started = Instant::now();
        let server = HostServer::bind_synthetic(config, 0).unwrap();
        let first = server.current_psks().unwrap();
        for _ in 1..8 {
            assert_eq!(server.current_psks().unwrap(), first);
        }
        let derivations = BOOTSTRAP_DERIVATIONS.with(|count| count.get());
        eprintln!("unchanged pairing window: {derivations} PBKDF2 derivations for 8 accepts, elapsed {:?}", started.elapsed());
        assert_eq!(
            derivations, 1,
            "unchanged PIN repeats 600000-round PBKDF2 per accept"
        );
    }

    #[test]
    fn cached_bootstrap_obeys_lockout_expiry_and_pairing_revocation() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        store
            .save(PairingRecord {
                id: "stored".into(),
                name: "stored".into(),
                key: [3; 32],
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent, _) = mpsc::channel();
        let mut server =
            HostServer::bind_synthetic(test_config(store.clone(), consent), 0).unwrap();
        assert_eq!(server.current_psks().unwrap().len(), 2);
        for _ in 0..5 {
            server
                .lockout
                .lock()
                .unwrap()
                .record_failure(Instant::now());
        }
        let paired = server.current_psks().unwrap();
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].identity(), "maho-p1.stored");
        server.lockout.lock().unwrap().begin_pairing();
        server.pairing_deadline = Some(Instant::now());
        assert_eq!(server.current_psks().unwrap(), paired);
        store.revoke("stored").unwrap();
        let disabled = server.current_psks().unwrap();
        assert_eq!(disabled.len(), 1);
        assert_eq!(disabled[0].identity(), "maho-disabled");
    }

    #[test]
    fn host_default_store_path_and_current_psks_isolation() {
        let default_path = PairingStore::default_path().unwrap();
        assert_eq!(
            default_path.file_name().and_then(|n| n.to_str()),
            Some("host-authorizations.json"),
            "Host default path must be host-authorizations.json"
        );

        let directory = tempdir().unwrap();
        // Place a legacy pairing-keys.json in the directory
        let legacy_file = directory.path().join("pairing-keys.json");
        fs::write(
            &legacy_file,
            br#"[{"id":"legacy-peer-1","name":"Legacy","key":"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=","addedAt":0.0}]"#,
        )
        .unwrap();

        // Host store pointed to host-authorizations.json in that directory must NOT import legacy-peer-1
        let host_file = directory.path().join("host-authorizations.json");
        let store = PairingStore::new(&host_file);
        assert!(store.load_all().unwrap().is_empty());

        let (consent, _) = mpsc::channel();
        let mut config = test_config(store.clone(), consent);
        config.bootstrap_pin = None;
        config.pairing_window = Duration::from_secs(0);
        let server = HostServer::bind_synthetic(config, 0).unwrap();
        let psks = server.current_psks().unwrap();
        // Since no bootstrap PIN and store is empty, psks only has the disabled fallback psk, never legacy-peer-1
        assert!(
            psks.iter().all(|p| p.identity() != "maho-p1.legacy-peer-1"),
            "Host current_psks must never contain legacy pairing records"
        );

        // Explicitly saved authorization in host store DOES appear in current_psks
        store
            .save(PairingRecord {
                id: "approved-inbound".into(),
                name: "Approved".into(),
                key: [7; 32],
                added_at_unix_ms: 1000,
            })
            .unwrap();
        let updated_psks = server.current_psks().unwrap();
        assert!(
            updated_psks
                .iter()
                .any(|p| p.identity() == "maho-p1.approved-inbound"),
            "Host current_psks must contain explicitly approved inbound authorization"
        );
    }

    #[cfg(target_os = "linux")]
    pub(super) fn admission_input(server: &HostServer) -> io::Result<LinuxInputInjector> {
        if server
            .refuse_input_injection
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        if let Some(input) = server.prepared_admission_input.lock().unwrap().take() {
            return Ok(input);
        }
        let geometry = probe_linux_input_geometry(server.config.output_name.as_deref())
            .unwrap_or_else(|| {
                crate::inject_linux::OutputGeometry::single_output(
                    server.config.display.pixel_width,
                    server.config.display.pixel_height,
                )
            });
        LinuxInputInjector::new(geometry)
    }

    fn prepare_admission_input(_server: &mut HostServer) {
        // Real uinput device registration contends across parallel tests. It is
        // a fixture prerequisite, not the TLS/consent wait being measured here.
        // Keep production construction and the single admission deadline intact.
        #[cfg(target_os = "linux")]
        {
            let started = Instant::now();
            let input = admission_input(_server).unwrap();
            *_server.prepared_admission_input.get_mut().unwrap() = Some(input);
            eprintln!("admission input prerequisite: {:?}", started.elapsed());
        }
    }

    fn pairing_deadline_scenario(approve: bool) {
        // Given: costly prerequisites are ready before the admission budget.
        let setup_started = Instant::now();
        let directory = tempdir().unwrap();
        let (consent, prompts) = mpsc::channel();
        let config = test_config(
            PairingStore::new(directory.path().join("keys.json")),
            consent,
        );
        let mut server = HostServer::bind_synthetic(config, 0).unwrap();
        prepare_admission_input(&mut server);
        let client = TlsPskClient::new(PskIdentity::bootstrap("12345678").unwrap()).unwrap();
        let tls = TlsPskServer::new(server.current_psks().unwrap()).unwrap();
        eprintln!(
            "pairing prerequisites (including both KDFs): {:?}",
            setup_started.elapsed()
        );
        let addr = server.tcp_addr().unwrap();
        let (deadline_tx, deadline_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let (socket, peer) = server.tcp_listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_millis(200);
            deadline_tx.send(deadline).unwrap();
            socket.set_nodelay(true).unwrap();
            let result = tls
                .accept_stream_until(socket, deadline)
                .map_err(SessionError::Tls)
                .and_then(|stream| {
                    let watch = SessionWatch::new(server.session_stall_timeout);
                    server.handle_connection(
                        stream,
                        peer,
                        deadline,
                        None,
                        &watch,
                        &PipelineSlot::default(),
                    )
                });
            done_tx.send((result, Instant::now())).unwrap();
        });
        let mut tcp = client.connect(addr).unwrap();
        let deadline = deadline_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        send_tcp_packet(
            &mut tcp,
            PacketType::PairingRequest,
            &PairingRequest {
                name: "deadline".into(),
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
        let prompt = prompts
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|error| {
                panic!(
                    "consent channel failed: {error:?}; host result: {:?}",
                    done_rx.try_recv()
                )
            });
        // When: actual consent delivery (and, if approved, a wire grant) proves
        // entry to the state under test. An earlier timeout is never success.
        eprintln!(
            "consent entered with {:?} remaining",
            deadline.checked_duration_since(Instant::now())
        );
        let retained_prompt = if approve {
            prompt.approve();
            let packet = tcp.read_frame().unwrap();
            assert_eq!(
                split_packet(&packet).unwrap().0.packet_type,
                PacketType::PairingGrant
            );
            eprintln!(
                "grant received with {:?} remaining",
                deadline.checked_duration_since(Instant::now())
            );
            None
        } else {
            Some(prompt)
        };
        let completion = done_rx.recv_timeout(Duration::from_secs(2));
        let _ = tcp
            .ssl_stream()
            .get_ref()
            .shutdown(std::net::Shutdown::Both);
        drop(tcp);
        drop(retained_prompt);
        worker.join().unwrap();
        // Then: the original absolute deadline ends this specific state while
        // the client (and pending consent sender) are still open.
        let (result, ended_at) = completion.expect("preauth deadline must release the host");
        assert!(ended_at >= deadline, "admission ended before its deadline");
        eprintln!(
            "admission completed {:?} after deadline: {result:?}",
            ended_at.duration_since(deadline)
        );
        if approve {
            assert!(
                matches!(result, Err(SessionError::Io(error)) if error.kind() == io::ErrorKind::TimedOut)
            );
        } else {
            assert!(matches!(result, Err(SessionError::ConsentTimeout)));
        }
    }

    #[test]
    fn preauth_deadline_bounds_pending_consent() {
        pairing_deadline_scenario(false);
    }

    #[test]
    fn preauth_deadline_bounds_granted_client_without_handshake() {
        pairing_deadline_scenario(true);
    }

    #[test]
    fn preauth_deadline_releases_idle_client_before_peer_disconnect() {
        // Given: a paired TLS client that sends no application handshake.
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        store
            .save(PairingRecord {
                id: "deadline-client".into(),
                name: "deadline".into(),
                key: [7; 32],
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent, _) = mpsc::channel();
        let mut config = test_config(store, consent);
        config.bootstrap_pin = None;
        let mut server = HostServer::bind_synthetic(config, 0).unwrap();
        prepare_admission_input(&mut server);
        let tls = TlsPskServer::new(server.current_psks().unwrap()).unwrap();
        let addr = server.tcp_addr().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let (socket, peer) = server.tcp_listener.accept().unwrap();
            socket.set_nodelay(true).unwrap();
            let stream = tls
                .accept_stream_until(socket, Instant::now() + Duration::from_secs(2))
                .unwrap();
            let deadline = Instant::now() + Duration::from_millis(50);
            ready_tx.send(deadline).unwrap();
            let watch = SessionWatch::new(server.session_stall_timeout);
            let result = server.handle_connection(
                stream,
                peer,
                deadline,
                None,
                &watch,
                &PipelineSlot::default(),
            );
            done_tx.send((result, Instant::now())).unwrap();
        });
        let client =
            TlsPskClient::new(PskIdentity::pairing("deadline-client", &[7; 32]).unwrap()).unwrap();
        let tcp = client.connect(addr).unwrap();
        let deadline = ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // When: the total application-handshake budget expires with the peer open.
        let completion = done_rx.recv_timeout(Duration::from_secs(2));
        let ended_before_peer = completion.is_ok();
        let shutdown = tcp
            .ssl_stream()
            .get_ref()
            .shutdown(std::net::Shutdown::Both);
        drop(tcp);
        worker.join().unwrap();
        assert!(shutdown.is_ok() || shutdown.unwrap_err().kind() == io::ErrorKind::NotConnected);
        // Then: the host, not peer disconnect, ends admission with an error.
        assert!(
            ended_before_peer,
            "idle preauth client monopolized host admission"
        );
        let (result, ended_at) = completion.unwrap();
        assert!(ended_at >= deadline, "admission ended before its deadline");
        assert!(
            matches!(result, Err(SessionError::Io(error)) if error.kind() == io::ErrorKind::TimedOut)
        );
    }

    #[test]
    fn admission_deadline_releases_silent_tls_then_accepts_paired_client() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        store
            .save(PairingRecord {
                id: "deadline-client".into(),
                name: "deadline".into(),
                key: [7; 32],
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent, _) = mpsc::channel();
        let mut config = test_config(store, consent);
        config.bootstrap_pin = None;
        let mut server = HostServer::bind_synthetic(config, 0).unwrap();
        server.preauth_timeout = Duration::from_millis(100);
        prepare_admission_input(&mut server);
        let addr = server.tcp_addr().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            done_tx.send(server.serve_next()).unwrap();
            done_tx.send(server.serve_next()).unwrap();
        });
        let silent = TcpStream::connect(addr).unwrap();
        let first = done_rx.recv_timeout(Duration::from_secs(1));
        let ended_before_peer = first.is_ok();
        let _ = silent.shutdown(std::net::Shutdown::Both);
        drop(silent);
        let first = match first {
            Ok(result) => result,
            Err(_) => done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        };
        let client =
            TlsPskClient::new(PskIdentity::pairing("deadline-client", &[7; 32]).unwrap()).unwrap();
        let socket = TcpStream::connect(addr).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut tcp = client.connect_stream(socket).unwrap();
        let handshake = Handshake {
            name: "deadline".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "deadline-client".into(),
            session_salt: [9; 16],
        };
        send_tcp_packet(
            &mut tcp,
            PacketType::Handshake,
            &handshake.encode().unwrap(),
        )
        .unwrap();
        assert_eq!(
            split_packet(&tcp.read_frame().unwrap())
                .unwrap()
                .0
                .packet_type,
            PacketType::HandshakeAck
        );
        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        let second = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.join().unwrap();
        assert!(
            ended_before_peer,
            "silent TLS peer monopolized serial accept"
        );
        assert!(
            matches!(first, Err(SessionError::Tls(TlsPskError::Io(error))) if error.kind() == io::ErrorKind::TimedOut)
        );
        assert!(second.is_ok());
    }
    use ferryx_rd_net::{PskIdentity, TlsPskClient};
    use tempfile::tempdir;

    #[test]
    fn input_injection_preserves_behavior_with_trace_only_metadata() {
        use tracing_subscriber::prelude::*;
        struct Levels(Arc<Mutex<Vec<tracing::Level>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Levels {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                self.0.lock().unwrap().push(*event.metadata().level());
            }
        }
        let levels = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Levels(levels.clone()));
        let event = InputEvent::decode(&[0; InputEvent::SIZE]).unwrap();
        let mut injected = Vec::new();
        tracing::subscriber::with_default(subscriber, || {
            inject_input(&event, |actual| {
                injected.push(actual.encode().unwrap());
                Ok::<(), io::Error>(())
            });
        });
        assert_eq!(injected, vec![event.encode().unwrap()]);
        assert_eq!(*levels.lock().unwrap(), vec![tracing::Level::TRACE]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn capture_overload_drops_frame_but_disconnection_stops_bridge() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(crate::encode_vt::Command::ForceKeyFrame).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let frame = || CaptureFrame {
            width: 2,
            height: 2,
            bytes_per_row: 8,
            bgra: vec![0; 16],
            captured_at: Instant::now(),
        };
        let worker = thread::spawn(move || {
            let keep_running = submit_capture_frame(&tx, frame());
            done_tx.send(keep_running).unwrap();
            tx
        });
        let completed = done_rx.recv_timeout(Duration::from_secs(2));
        // Release the stalled baseline before asserting, so RED leaves no worker behind.
        drop(rx);
        let tx = worker.join().unwrap();
        assert_eq!(completed, Ok(true));
        assert!(!submit_capture_frame(&tx, frame()));
    }

    struct LifecycleSource {
        full: mpsc::Sender<()>,
        stopped: mpsc::Sender<()>,
        sender_exit: mpsc::Sender<()>,
    }

    struct LifecycleHandle {
        producer: Option<thread::JoinHandle<()>>,
        exited: Receiver<()>,
        stopped: mpsc::Sender<()>,
    }

    impl MediaSource for LifecycleSource {
        fn sender_exited(&self) {
            self.sender_exit.send(()).unwrap();
        }
        fn start_with_capabilities(
            &self,
            sender: SyncSender<MediaEvent>,
            _peer: Capabilities,
        ) -> Result<Box<dyn MediaHandle>, SessionError> {
            let full = self.full.clone();
            let (exit_tx, exited) = mpsc::channel();
            let producer = thread::spawn(move || {
                let now = Instant::now();
                let frame = VideoFrame {
                    data: vec![0, 0, 0, 1, 0x26],
                    is_key_frame: true,
                    capture_at: now,
                    encode_started_at: now,
                    encode_completed_at: now,
                };
                for _ in 0..SESSION_MEDIA_QUEUE_DEPTH {
                    sender.send(MediaEvent::Video(frame.clone())).unwrap();
                }
                assert!(matches!(
                    sender.try_send(MediaEvent::Video(frame.clone())),
                    Err(mpsc::TrySendError::Full(_))
                ));
                full.send(()).unwrap();
                while sender.send(MediaEvent::Video(frame.clone())).is_ok() {}
                exit_tx.send(()).unwrap();
            });
            Ok(Box::new(LifecycleHandle {
                producer: Some(producer),
                exited,
                stopped: self.stopped.clone(),
            }))
        }
    }

    impl MediaHandle for LifecycleHandle {
        fn force_key_frame(&self) -> Result<(), SessionError> {
            Ok(())
        }
        fn update_bitrate(&self, _: u32) -> Result<(), SessionError> {
            Ok(())
        }
        fn stop(&mut self) {
            self.exited
                .recv_timeout(Duration::from_secs(2))
                .expect("producer exit before join");
            self.producer.take().unwrap().join().unwrap();
            self.stopped.send(()).unwrap();
        }
    }

    fn lifecycle_scenario(malformed: bool) {
        // Given: real paired TLS and an owned producer filling the actual media queue.
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [3; 32];
        store
            .save(PairingRecord {
                id: "lifecycle".into(),
                name: "fixture".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent, _) = mpsc::channel();
        let (full_tx, full_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel();
        let (sender_exit, sender_exited) = mpsc::channel();
        let server = HostServer::bind_with_media(
            test_config(store, consent),
            Arc::new(LifecycleSource {
                full: full_tx,
                stopped: stop_tx,
                sender_exit,
            }),
        )
        .unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let udp_addr = server.udp_addr().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let (tcp, peer) = server.tcp_listener.accept().unwrap();
            let tls = TlsPskServer::new(server.current_psks().unwrap()).unwrap();
            let result = server.handle_connection(
                tls.accept_stream(tcp).unwrap(),
                peer,
                Instant::now() + server.preauth_timeout,
                None,
                &SessionWatch::new(server.session_stall_timeout),
                &PipelineSlot::default(),
            );
            done_tx.send(result).unwrap();
        });
        let client = TlsPskClient::new(PskIdentity::pairing("lifecycle", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        tcp.ssl_stream_mut()
            .get_mut()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let handshake = Handshake {
            name: "fixture".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "lifecycle".into(),
            session_salt: [5; 16],
        };
        send_tcp_packet(
            &mut tcp,
            PacketType::Handshake,
            &handshake.encode().unwrap(),
        )
        .unwrap();
        assert_eq!(
            split_packet(&tcp.read_frame().unwrap())
                .unwrap()
                .0
                .packet_type,
            PacketType::HandshakeAck
        );
        full_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        // When: disconnect before discovery, or corrupt control after real UDP output.
        if malformed {
            let mut c2h = DatagramCipher::derive(&key, &[5; 16], Direction::ClientToHost).unwrap();
            let reg = c2h
                .seal_datagram(&PacketHeader::new(PacketType::Ping, 0, 0, 0), &[])
                .unwrap();
            udp.send_to(&reg, udp_addr).unwrap();
            let mut buffer = [0; 2048];
            let (length, _) = udp.recv_from(&mut buffer).unwrap();
            let mut cipher =
                DatagramCipher::derive(&key, &[5; 16], Direction::HostToClient).unwrap();
            assert_eq!(
                cipher
                    .open_datagram(&buffer[..length])
                    .unwrap()
                    .0
                    .packet_type,
                PacketType::FrameHeader
            );
            send_tcp_packet(&mut tcp, PacketType::Control, &[]).unwrap();
        } else {
            send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        }
        // Then: producer is disconnected and joined before the session completes.
        let stopped = stop_rx.recv_timeout(Duration::from_secs(3));
        let done = done_rx.recv_timeout(Duration::from_secs(3));
        let joined = worker.join();
        assert!(
            stopped.is_ok(),
            "owned producer must be stopped and joined: {stopped:?}"
        );
        assert!(joined.is_ok());
        if malformed {
            sender_exited.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        let result = done.unwrap();
        if malformed {
            assert!(matches!(result, Err(SessionError::Codec(_))));
        } else {
            assert!(result.is_ok());
        }
    }

    #[test]
    fn disconnect_before_udp_unblocks_full_media_queue() {
        lifecycle_scenario(false);
    }

    #[test]
    fn protocol_error_stops_all_media_workers() {
        lifecycle_scenario(true);
    }

    fn test_config(store: PairingStore, consent_sender: mpsc::Sender<ConsentPrompt>) -> HostConfig {
        HostConfig {
            tcp_addr: "127.0.0.1:0".parse().unwrap(),
            udp_addr: "127.0.0.1:0".parse().unwrap(),
            bootstrap_pin: Some("12345678".into()),
            pairing_window: Duration::from_secs(5),
            pairing_store: store,
            host_name: "test-host".into(),
            display: DisplayInfo {
                desktop_x: 0,
                desktop_y: 0,
                logical_width: 640,
                logical_height: 360,
                pixel_width: 640,
                pixel_height: 360,
                scale_factor_milli: 1_000,
            },
            frames_per_second: 60,
            bitrate: 12_000_000,
            capture_audio: false,
            output_name: None,
            consent_sender: Some(consent_sender),
            allow_input: Arc::new(AtomicBool::new(true)),
            allow_clipboard: Arc::new(AtomicBool::new(true)),
            allow_microphone: Arc::new(AtomicBool::new(false)),
            max_udp_payload_bytes: DEFAULT_MAX_UDP_PAYLOAD_BYTES,
        }
    }

    fn decode_tcp_packet(packet: &[u8]) -> (PacketHeader, &[u8]) {
        split_packet(packet).unwrap()
    }

    #[test]
    fn resolve_output_target_precedence_and_strict_explicit_matching() {
        let monitors_focused: serde_json::Value = serde_json::json!([
            {"name": "DP-1", "focused": false},
            {"name": "HDMI-A-1", "focused": true}
        ]);
        let monitors_none_focused: serde_json::Value = serde_json::json!([
            {"name": "DP-1", "focused": false},
            {"name": "HDMI-A-1", "focused": false}
        ]);
        let empty_monitors: serde_json::Value = serde_json::json!([]);

        // 1. Explicit CLI argument takes highest precedence over env and compositor
        assert_eq!(
            resolve_output_target(
                Some("DP-2".to_string()),
                Some("HDMI-A-1".to_string()),
                Some(&monitors_focused),
            ),
            Some("DP-2".to_string())
        );

        // 2. Whitespace-only CLI argument falls through to env
        assert_eq!(
            resolve_output_target(
                Some("   ".to_string()),
                Some("HDMI-A-1".to_string()),
                Some(&monitors_focused),
            ),
            Some("HDMI-A-1".to_string())
        );

        // 3. Explicit env variable takes precedence over compositor when CLI is absent
        assert_eq!(
            resolve_output_target(None, Some("HDMI-A-1".to_string()), Some(&monitors_focused),),
            Some("HDMI-A-1".to_string())
        );

        // 4. Explicit non-existent target in env is strictly preserved (never silently redirected)
        assert_eq!(
            resolve_output_target(
                None,
                Some("NON_EXISTENT_MONITOR".to_string()),
                Some(&monitors_focused),
            ),
            Some("NON_EXISTENT_MONITOR".to_string())
        );

        // 5. Auto-detect with focused monitor selects the focused monitor
        assert_eq!(
            resolve_output_target(None, None, Some(&monitors_focused)),
            Some("HDMI-A-1".to_string())
        );

        // 6. Auto-detect with no focused monitor falls back to first named monitor
        assert_eq!(
            resolve_output_target(None, None, Some(&monitors_none_focused)),
            Some("DP-1".to_string())
        );

        // 7. Auto-detect with empty monitors array returns None
        assert_eq!(
            resolve_output_target(None, None, Some(&empty_monitors)),
            None
        );

        // 8. Auto-detect with no compositor data returns None
        assert_eq!(resolve_output_target(None, None, None), None);
    }

    #[test]
    fn select_focused_output_finds_focused_or_falls_back_to_first() {
        let json_with_focused: serde_json::Value = serde_json::json!([
            {"name": "DP-1", "focused": false},
            {"name": "HDMI-A-1", "focused": true}
        ]);
        assert_eq!(
            select_focused_output(&json_with_focused),
            Some("HDMI-A-1".to_string())
        );

        let json_no_focused: serde_json::Value = serde_json::json!([
            {"name": "HDMI-A-1", "focused": false},
            {"name": "DP-1", "focused": false}
        ]);
        assert_eq!(
            select_focused_output(&json_no_focused),
            Some("HDMI-A-1".to_string())
        );

        let empty_array: serde_json::Value = serde_json::json!([]);
        assert_eq!(select_focused_output(&empty_array), None);

        let not_an_array: serde_json::Value = serde_json::json!({"name": "HDMI-A-1"});
        assert_eq!(select_focused_output(&not_an_array), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_hyprland_signature_falls_back_to_rediscovered_instance() {
        // A daemon that outlives a Hyprland restart keeps the dead signature in
        // its environment. `hyprctl -i <stale>` fails, and treating that as "no
        // compositor" degraded input geometry to a single-output fallback, so
        // the pointer was scaled across the wrong desktop width.
        let stale = "efb5_1790252082_167242086";
        let live = "efb5_1790252620_1733994707";
        let older = "efb5_1789367143_909438767";
        let candidates = vec![live.to_owned(), stale.to_owned(), older.to_owned()];
        let monitors = serde_json::json!([{"name": "HDMI-A-2"}]);
        let mut probed: Vec<Option<String>> = Vec::new();

        let resolved = hyprland_monitors_from_candidates(Some(stale), &candidates, |sig| {
            probed.push(sig.map(str::to_owned));
            (sig == Some(live)).then(|| monitors.clone())
        });

        assert_eq!(resolved, Some(monitors));
        assert_eq!(
            probed,
            vec![Some(stale.to_owned()), Some(live.to_owned())],
            "a stale signature must be retried against the newest live instance"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_hyprland_signature_is_used_without_rediscovery() {
        let live = "efb5_1790252620_1733994707";
        let candidates = vec![live.to_owned(), "other".to_owned()];
        let monitors = serde_json::json!([{"name": "HDMI-A-2"}]);
        let mut probes = 0_u32;

        let resolved = hyprland_monitors_from_candidates(Some(live), &candidates, |_| {
            probes += 1;
            Some(monitors.clone())
        });

        assert_eq!(resolved, Some(monitors));
        assert_eq!(probes, 1, "a live signature must be probed exactly once");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn empty_or_absent_signature_uses_candidates_then_bare_probe() {
        let monitors = serde_json::json!([{"name": "HDMI-A-2"}]);

        // An empty inherited signature is not a candidate at all.
        let candidates = vec!["live".to_owned()];
        let mut probed: Vec<Option<String>> = Vec::new();
        let resolved = hyprland_monitors_from_candidates(Some(""), &candidates, |sig| {
            probed.push(sig.map(str::to_owned));
            (sig == Some("live")).then(|| monitors.clone())
        });
        assert_eq!(resolved, Some(monitors));
        assert_eq!(probed, vec![Some("live".to_owned())]);

        // With nothing discoverable the bare probe still runs; the caller then
        // falls back to the single-output geometry it already owned.
        let mut bare: Vec<Option<String>> = Vec::new();
        let resolved = hyprland_monitors_from_candidates(None, &[], |sig| {
            bare.push(sig.map(str::to_owned));
            None
        });
        assert_eq!(resolved, None);
        assert_eq!(bare, vec![None]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_signature_is_not_reprobed_as_a_candidate() {
        // The stale signature is already known-dead, so discovery must not
        // spend a second `hyprctl` round trip on it.
        let stale = "efb5_1790252082_167242086";
        let candidates = vec![stale.to_owned(), "live".to_owned()];
        let mut probed: Vec<Option<String>> = Vec::new();

        let resolved = hyprland_monitors_from_candidates(Some(stale), &candidates, |sig| {
            probed.push(sig.map(str::to_owned));
            None
        });

        assert_eq!(resolved, None);
        assert_eq!(
            probed,
            vec![Some(stale.to_owned()), Some("live".to_owned()), None],
            "the stale signature must not be retried during discovery"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn regression_multi_monitor_output_geometry_matches_desktop_topology() {
        // 1. Live Linux scenario from diagnosis:
        // HDMI-A-2: 3840x1600 at (0, 0), HEADLESS-1: 2560x1440 at (3840, 0).
        // Total desktop bounding box: 6400x1600.
        let monitors = serde_json::json!([
            {
                "name": "HDMI-A-2",
                "x": 0,
                "y": 0,
                "width": 3840,
                "height": 1600,
                "scale": 1.0,
                "transform": 0,
                "focused": true,
                "disabled": false
            },
            {
                "name": "HEADLESS-1",
                "x": 3840,
                "y": 0,
                "width": 2560,
                "height": 1440,
                "scale": 1.0,
                "transform": 0,
                "focused": false,
                "disabled": false
            }
        ]);

        let hdmi =
            output_geometry_from_monitors(&monitors, Some("HDMI-A-2")).expect("HDMI-A-2 geometry");
        assert_eq!(hdmi.desktop_x, 0);
        assert_eq!(hdmi.desktop_y, 0);
        assert_eq!(hdmi.desktop_width, 6400);
        assert_eq!(hdmi.desktop_height, 1600);
        assert_eq!(hdmi.x, 0);
        assert_eq!(hdmi.y, 0);
        assert_eq!(hdmi.width, 3840);
        assert_eq!(hdmi.height, 1600);

        // Verification of coordinate mapping on the 6400x1600 desktop:
        // Right edge of HDMI-A-2 (x = 1.0) must map to pixel 3839 within the 6400 uinput range,
        // preventing the horizontal scaling bug where 3839 was scaled across 6400.
        let (mapped_x, _) = crate::inject_linux::map_normalized_to_output(1.0, 0.5, hdmi);
        assert_eq!(mapped_x, 3839);

        // Selecting HEADLESS-1 on the same topology:
        let headless = output_geometry_from_monitors(&monitors, Some("HEADLESS-1"))
            .expect("HEADLESS-1 geometry");
        assert_eq!(headless.desktop_width, 6400);
        assert_eq!(headless.desktop_height, 1600);
        assert_eq!(headless.x, 3840);
        assert_eq!(headless.y, 0);
        assert_eq!(headless.width, 2560);
        assert_eq!(headless.height, 1440);

        // 2. Omarchy live compositor arrangement:
        // HEADLESS-1 at (0, 0) 2560x1440, HDMI-A-2 at (2560, 0) 3840x1600.
        let omarchy_monitors = serde_json::json!([
            {
                "name": "HEADLESS-1",
                "x": 0,
                "y": 0,
                "width": 2560,
                "height": 1440,
                "scale": 1.0,
                "transform": 0,
                "focused": false,
                "disabled": false
            },
            {
                "name": "HDMI-A-2",
                "x": 2560,
                "y": 0,
                "width": 3840,
                "height": 1600,
                "scale": 1.0,
                "transform": 0,
                "focused": true,
                "disabled": false
            }
        ]);

        let omarchy_hdmi = output_geometry_from_monitors(&omarchy_monitors, Some("HDMI-A-2"))
            .expect("Omarchy HDMI-A-2 geometry");
        assert_eq!(omarchy_hdmi.desktop_width, 6400);
        assert_eq!(omarchy_hdmi.desktop_height, 1600);
        assert_eq!(omarchy_hdmi.x, 2560);
        assert_eq!(omarchy_hdmi.y, 0);
        assert_eq!(omarchy_hdmi.width, 3840);
        assert_eq!(omarchy_hdmi.height, 1600);

        let (left_x, _) = crate::inject_linux::map_normalized_to_output(0.0, 1.0, omarchy_hdmi);
        let (right_x, _) = crate::inject_linux::map_normalized_to_output(1.0, 1.0, omarchy_hdmi);
        assert_eq!(left_x, 2560);
        assert_eq!(right_x, 6399);

        // 3. Fallback to focused or first monitor when target_output_name is None:
        let auto_focused =
            output_geometry_from_monitors(&omarchy_monitors, None).expect("auto-focused geometry");
        assert_eq!(auto_focused, omarchy_hdmi);

        // 4. Negative desktop origin:
        let negative_monitors = serde_json::json!([
            {
                "name": "DP-1",
                "x": -1920,
                "y": -1080,
                "width": 1920,
                "height": 1080,
                "scale": 1.0,
                "transform": 0,
                "disabled": false
            },
            {
                "name": "PRIMARY",
                "x": 0,
                "y": 0,
                "width": 2560,
                "height": 1440,
                "scale": 1.0,
                "transform": 0,
                "disabled": false
            }
        ]);
        let neg_geom = output_geometry_from_monitors(&negative_monitors, Some("DP-1"))
            .expect("negative origin geometry");
        assert_eq!(neg_geom.desktop_x, -1920);
        assert_eq!(neg_geom.desktop_y, -1080);
        assert_eq!(neg_geom.desktop_width, 4480);
        assert_eq!(neg_geom.desktop_height, 2520);
        assert_eq!(neg_geom.x, -1920);
        assert_eq!(neg_geom.y, -1080);

        // 5. Scaling and rotation transforms:
        let transformed_monitors = serde_json::json!([
            {
                "name": "SCALED-4K",
                "x": 0,
                "y": 0,
                "width": 3840,
                "height": 2160,
                "scale": 2.0,
                "transform": 0,
                "disabled": false
            },
            {
                "name": "ROTATED-PORTRAIT",
                "x": 1920,
                "y": 0,
                "width": 1920,
                "height": 1080,
                "scale": 1.0,
                "transform": 1,
                "disabled": false
            },
            {
                "name": "OFFLINE",
                "x": 9999,
                "y": 9999,
                "width": 1920,
                "height": 1080,
                "disabled": true
            }
        ]);
        let scaled = output_geometry_from_monitors(&transformed_monitors, Some("SCALED-4K"))
            .expect("scaled geometry");
        assert_eq!(scaled.width, 1920);
        assert_eq!(scaled.height, 1080);
        // Total desktop without disabled monitor:
        // SCALED-4K: (0,0) -> 1920x1080. ROTATED-PORTRAIT: (1920,0) -> 1080x1920.
        // desktop: x: 0..3000, y: 0..1920.
        assert_eq!(scaled.desktop_width, 3000);
        assert_eq!(scaled.desktop_height, 1920);

        // 6. Explicit target missing must strictly return None (never silently fallback):
        assert_eq!(
            output_geometry_from_monitors(&monitors, Some("NON_EXISTENT")),
            None,
            "missing explicit target must return None"
        );

        // 7. Invalid / empty monitors returns None:
        let empty = serde_json::json!([]);
        assert_eq!(output_geometry_from_monitors(&empty, None), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn deterministic_exact_target_selection_and_fallback_precedence() {
        let monitors = serde_json::json!([
            {
                "name": "DP-1",
                "x": 0,
                "y": 0,
                "width": 1920,
                "height": 1080,
                "scale": 1.0,
                "transform": 0,
                "focused": false,
                "disabled": false
            },
            {
                "name": "HDMI-A-1",
                "x": 1920,
                "y": 0,
                "width": 2560,
                "height": 1440,
                "scale": 1.0,
                "transform": 0,
                "focused": true,
                "disabled": false
            }
        ]);

        // Explicit target match selects exact target
        let exact_dp =
            output_geometry_from_monitors(&monitors, Some("DP-1")).expect("exact DP-1 selection");
        assert_eq!(exact_dp.x, 0);
        assert_eq!(exact_dp.width, 1920);

        let exact_hdmi = output_geometry_from_monitors(&monitors, Some("HDMI-A-1"))
            .expect("exact HDMI-A-1 selection");
        assert_eq!(exact_hdmi.x, 1920);
        assert_eq!(exact_hdmi.width, 2560);

        // Explicit target missing must strictly return None (must NOT silently fall back to focused HDMI-A-1)
        assert_eq!(
            output_geometry_from_monitors(&monitors, Some("NON_EXISTENT")),
            None
        );

        // Auto-detect with focused monitor selects the focused monitor
        let auto_focused =
            output_geometry_from_monitors(&monitors, None).expect("auto focused selection");
        assert_eq!(auto_focused.x, 1920);
        assert_eq!(auto_focused.width, 2560);

        // Auto-detect with no focused monitor falls back to first available monitor
        let monitors_none_focused = serde_json::json!([
            {
                "name": "DP-1",
                "x": 0,
                "y": 0,
                "width": 1920,
                "height": 1080,
                "scale": 1.0,
                "transform": 0,
                "focused": false,
                "disabled": false
            },
            {
                "name": "HDMI-A-1",
                "x": 1920,
                "y": 0,
                "width": 2560,
                "height": 1440,
                "scale": 1.0,
                "transform": 0,
                "focused": false,
                "disabled": false
            }
        ]);
        let auto_first = output_geometry_from_monitors(&monitors_none_focused, None)
            .expect("auto first selection");
        assert_eq!(auto_first.x, 0);
        assert_eq!(auto_first.width, 1920);
    }

    #[test]
    fn pre_auth_gating_refuses_input_and_control() {
        assert!(!SessionState::PreAuth.allows(PacketType::InputEvent));
        assert!(!SessionState::PreAuth.allows(PacketType::Control));
        assert!(SessionState::PreAuth.allows(PacketType::PairingRequest));
        assert!(SessionState::Authenticated.allows(PacketType::InputEvent));
    }

    #[test]
    fn lockout_disables_bootstrap_after_five_failures() {
        let now = Instant::now();
        let mut lockout = BootstrapLockout::default();
        lockout.begin_pairing();
        for attempt in 0..4 {
            assert!(!lockout.record_failure(now + Duration::from_secs(attempt)));
        }
        assert!(lockout.record_failure(now + Duration::from_secs(4)));
        assert!(!lockout.is_allowed(now + Duration::from_secs(5)));
    }

    #[test]
    fn direction_keys_arm_and_only_matching_direction_opens() {
        let key = [7_u8; 32];
        let salt = [9_u8; 16];
        let header = PacketHeader::new(PacketType::Ping, 1, 2, 0);
        let mut host_send = DatagramCipher::derive(&key, &salt, Direction::HostToClient).unwrap();
        let mut client_receive =
            DatagramCipher::derive(&key, &salt, Direction::HostToClient).unwrap();
        let mut wrong = DatagramCipher::derive(&key, &salt, Direction::ClientToHost).unwrap();
        let datagram = host_send.seal_datagram(&header, b"armed").unwrap();
        assert_eq!(client_receive.open_datagram(&datagram).unwrap().1, b"armed");
        assert!(wrong.open_datagram(&datagram).is_err());
    }

    #[test]
    fn pairing_store_mirrors_swift_json_and_is_mode_0600() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let record = PairingRecord {
            id: "id".into(),
            name: "client".into(),
            key: [3; 32],
            added_at_unix_ms: 1_700_000_000_000,
        };
        store.save(record.clone()).unwrap();
        assert_eq!(store.load("id").unwrap(), Some(record));
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(store.path()).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let json: serde_json::Value =
            serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
        assert!(json[0]["key"].is_string());
        assert!(json[0]["addedAt"].is_number());
    }

    #[test]
    fn timestamp_stats_round_trip() {
        let stats = TimestampStats {
            frame_id: 7,
            capture_us: 10,
            encode_start_us: 20,
            encode_end_us: 30,
            send_us: 40,
        };
        assert_eq!(TimestampStats::decode(&stats.encode()), Some(stats));
    }

    #[test]
    fn scripted_loopback_pairs_arms_ciphers_and_receives_ten_timestamped_frames() {
        scripted_loopback(false, true);
    }

    /// A host that cannot create its input injector (no uinput access and no X server) used
    /// to drop the connection right after TLS, which a viewer saw as an unexpected EOF.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_without_input_injection_streams_view_only() {
        scripted_loopback(true, true);
    }

    /// An older viewer does not know the notice, so it must only get the withdrawn permissions.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_viewer_without_input_status_is_never_sent_the_notice() {
        scripted_loopback(true, false);
    }

    /// A source that behaves like a live encoder: it produces until it is stopped and answers a
    /// key frame request with one. A viewer registers its UDP address some time after the
    /// handshake, by when the queued delta frames are past their send deadline and the host asks
    /// for a key frame; a source that had already finished could not answer.
    struct LiveSource;

    struct LiveHandle {
        stopped: Arc<std::sync::atomic::AtomicBool>,
        key_frame: Arc<std::sync::atomic::AtomicBool>,
        producer: Option<thread::JoinHandle<()>>,
    }

    impl MediaSource for LiveSource {
        fn start_with_capabilities(
            &self,
            sender: SyncSender<MediaEvent>,
            _peer: Capabilities,
        ) -> Result<Box<dyn MediaHandle>, SessionError> {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let key_frame = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let (producer_stopped, producer_key_frame) =
                (Arc::clone(&stopped), Arc::clone(&key_frame));
            let producer = thread::spawn(move || {
                let mut index = 0_u8;
                while !producer_stopped.load(Ordering::Acquire) {
                    let capture_at = Instant::now();
                    let encode_started_at = Instant::now();
                    let is_key_frame = producer_key_frame.swap(false, Ordering::AcqRel);
                    let nalu = [0x26, 0x01, index];
                    let mut data = (nalu.len() as u32).to_be_bytes().to_vec();
                    data.extend_from_slice(&nalu);
                    let frame = VideoFrame {
                        data,
                        is_key_frame,
                        capture_at,
                        encode_started_at,
                        encode_completed_at: Instant::now(),
                    };
                    match sender.try_send(MediaEvent::Video(frame)) {
                        Ok(()) => {}
                        Err(mpsc::TrySendError::Full(_)) => {
                            producer_key_frame.fetch_or(is_key_frame, Ordering::AcqRel);
                        }
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                    index = index.wrapping_add(1);
                    // The frame cadence, not a wait for anything in the test.
                    thread::park_timeout(Duration::from_millis(10));
                }
            });
            Ok(Box::new(LiveHandle {
                stopped,
                key_frame,
                producer: Some(producer),
            }))
        }
    }

    impl MediaHandle for LiveHandle {
        fn force_key_frame(&self) -> Result<(), SessionError> {
            self.key_frame.store(true, Ordering::Release);
            Ok(())
        }

        fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
            Ok(())
        }

        fn stop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            if let Some(producer) = self.producer.take() {
                producer.thread().unpark();
                producer.join().unwrap();
            }
        }
    }

    fn scripted_loopback(refuse_input: bool, input_status: bool) {
        let expect_notice = refuse_input && input_status;
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let (consent_tx, consent_rx) = mpsc::channel();
        let server =
            HostServer::bind_with_media(test_config(store, consent_tx), Arc::new(LiveSource))
                .unwrap();
        #[cfg(target_os = "linux")]
        server
            .refuse_input_injection
            .store(refuse_input, std::sync::atomic::Ordering::SeqCst);
        let tcp_addr = server.tcp_addr().unwrap();
        let udp_addr = server.udp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());
        let consent_thread = thread::spawn(move || {
            let prompt = consent_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(prompt.client_name, "scripted-client");
            prompt.approve();
        });

        let client = TlsPskClient::new(PskIdentity::bootstrap("12345678").unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let request = PairingRequest {
            name: "scripted-client".into(),
        };
        let mut packet = PacketHeader::new(PacketType::PairingRequest, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&request.encode().unwrap());
        tcp.write_frame(&packet).unwrap();
        let grant_packet = tcp.read_frame().unwrap();
        let (header, payload) = decode_tcp_packet(&grant_packet);
        assert_eq!(header.packet_type, PacketType::PairingGrant);
        let grant = PairingGrant::decode(payload).unwrap();

        let salt = [0x55_u8; 16];
        let handshake = Handshake {
            name: "scripted-client".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION
                | Capabilities::GUEST_PERMISSIONS
                | if input_status {
                    Capabilities::INPUT_STATUS
                } else {
                    Capabilities::empty()
                },
            pairing_id: grant.pairing_id,
            session_salt: salt,
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();
        let mut acknowledged = false;
        let mut permissions = None;
        let mut unavailable = false;
        for _ in 0..32 {
            let frame = tcp.read_frame().unwrap();
            let (header, payload) = decode_tcp_packet(&frame);
            match header.packet_type {
                PacketType::HandshakeAck => acknowledged = true,
                PacketType::Control => match ControlMessage::decode(payload).unwrap() {
                    ControlMessage::GuestPermissions(sent) => permissions = Some(sent),
                    ControlMessage::InputUnavailable => unavailable = true,
                    _ => {}
                },
                _ => {}
            }
            if acknowledged && permissions.is_some() && (unavailable || !expect_notice) {
                break;
            }
        }
        assert!(acknowledged);
        let permissions = permissions.expect("host announces its permissions");
        assert_eq!(unavailable, expect_notice);
        if refuse_input {
            assert!(!permissions.keyboard && !permissions.mouse);
            // A click on a view-only session is refused outright, not held for later.
            let click = InputEvent {
                event_type: ferryx_rd_proto::InputEventType::LeftMouseDown,
                x: 0.5,
                y: 0.5,
                key_code: 0,
                modifiers: ferryx_rd_proto::Modifiers::empty(),
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            };
            let mut packet = PacketHeader::new(PacketType::InputEvent, 0, 7, 0)
                .encode()
                .unwrap();
            packet.extend_from_slice(&click.encode().unwrap());
            tcp.write_frame(&packet).unwrap();
            let ack = (0..32)
                .find_map(|_| {
                    let frame = tcp.read_frame().unwrap();
                    let (header, payload) = decode_tcp_packet(&frame);
                    if header.packet_type != PacketType::Control {
                        return None;
                    }
                    match ControlMessage::decode(payload).unwrap() {
                        ControlMessage::InputAck(ack) => Some(ack),
                        ControlMessage::InputUnavailable => {
                            assert!(expect_notice, "an older viewer was sent the notice");
                            None
                        }
                        _ => None,
                    }
                })
                .expect("the host answers a refused click");
            assert!(!ack.success);
            assert_eq!(ack.error_code, 2);
        }

        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut c2h = DatagramCipher::derive(&grant.key, &salt, Direction::ClientToHost).unwrap();
        let reg = c2h
            .seal_datagram(&PacketHeader::new(PacketType::Ping, 0, 0, 0), &[])
            .unwrap();
        udp.send_to(&reg, udp_addr).unwrap();
        let mut receive =
            DatagramCipher::derive(&grant.key, &salt, Direction::HostToClient).unwrap();
        let mut buffer = [0_u8; 2_048];
        let mut timestamps = Vec::new();
        while timestamps.len() < 10 {
            let (length, _) = udp.recv_from(&mut buffer).unwrap();
            let (header, payload) = receive.open_datagram(&buffer[..length]).unwrap();
            if header.packet_type == PacketType::Ping {
                if let Some(stats) = TimestampStats::decode(&payload) {
                    assert!(stats.capture_us <= stats.encode_start_us);
                    assert!(stats.encode_start_us <= stats.encode_end_us);
                    assert!(stats.encode_end_us <= stats.send_us);
                    timestamps.push(stats);
                }
            }
        }
        assert!(timestamps
            .windows(2)
            .all(|pair| pair[0].frame_id < pair[1].frame_id));
        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        consent_thread.join().unwrap();
        server_thread.join().unwrap();
    }

    struct BitrateRecordSource {
        bitrates: Arc<Mutex<Vec<u32>>>,
    }

    struct BitrateRecordHandle {
        bitrates: Arc<Mutex<Vec<u32>>>,
    }

    impl MediaSource for BitrateRecordSource {
        fn start_with_capabilities(
            &self,
            _sender: SyncSender<MediaEvent>,
            _peer: Capabilities,
        ) -> Result<Box<dyn MediaHandle>, SessionError> {
            Ok(Box::new(BitrateRecordHandle {
                bitrates: Arc::clone(&self.bitrates),
            }))
        }
    }

    impl MediaHandle for BitrateRecordHandle {
        fn force_key_frame(&self) -> Result<(), SessionError> {
            Ok(())
        }
        fn update_bitrate(&self, bitrate: u32) -> Result<(), SessionError> {
            self.bitrates.lock().unwrap().push(bitrate);
            Ok(())
        }
        fn stop(&mut self) {}
    }

    #[test]
    fn bitrate_adjust_updates_encoder_and_rejects_malformed_limits() {
        // Given: paired host server with tracked media handle.
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x5a; 32];
        store
            .save(PairingRecord {
                id: "bitrate-test".into(),
                name: "fixture".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let bitrates = Arc::new(Mutex::new(Vec::new()));
        let source = Arc::new(BitrateRecordSource {
            bitrates: Arc::clone(&bitrates),
        });
        let server = HostServer::bind_with_media(config, source).unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client =
            TlsPskClient::new(PskIdentity::pairing("bitrate-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "scripted-client".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "bitrate-test".into(),
            session_salt: [0x33; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();
        let ack = tcp.read_frame().unwrap();
        assert_eq!(
            decode_tcp_packet(&ack).0.packet_type,
            PacketType::HandshakeAck
        );

        // When: client submits malformed non-positive and valid positive bitrates.
        send_tcp_control(
            &mut tcp,
            ControlMessage::BitrateAdjust(BitrateAdjust { target_bitrate: 0 }),
        )
        .unwrap();
        send_tcp_control(
            &mut tcp,
            ControlMessage::BitrateAdjust(BitrateAdjust {
                target_bitrate: -100,
            }),
        )
        .unwrap();
        send_tcp_control(
            &mut tcp,
            ControlMessage::BitrateAdjust(BitrateAdjust {
                target_bitrate: 4_000_000,
            }),
        )
        .unwrap();
        send_tcp_control(
            &mut tcp,
            ControlMessage::BitrateAdjust(BitrateAdjust {
                target_bitrate: 15_000_000,
            }),
        )
        .unwrap();
        send_tcp_control(&mut tcp, ControlMessage::Ping).unwrap();
        let pong = tcp.read_frame().unwrap();
        let (header, payload) = decode_tcp_packet(&pong);
        assert_eq!(header.packet_type, PacketType::Control);
        assert_eq!(
            ControlMessage::decode(payload).unwrap(),
            ControlMessage::Pong
        );

        // Then: host applied only positive bitrates to media encoder in exact order.
        assert_eq!(*bitrates.lock().unwrap(), vec![4_000_000, 15_000_000]);

        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
    }

    #[test]
    fn stream_configuration_negotiates_valid_and_rejects_invalid_values() {
        // Given: paired host server with tracked media handle.
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x7c; 32];
        store
            .save(PairingRecord {
                id: "config-test".into(),
                name: "fixture".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let bitrates = Arc::new(Mutex::new(Vec::new()));
        let source = Arc::new(BitrateRecordSource {
            bitrates: Arc::clone(&bitrates),
        });
        let server = HostServer::bind_with_media(config, source).unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client = TlsPskClient::new(PskIdentity::pairing("config-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "scripted-client".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "config-test".into(),
            session_salt: [0x88; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();
        let ack = tcp.read_frame().unwrap();
        assert_eq!(
            decode_tcp_packet(&ack).0.packet_type,
            PacketType::HandshakeAck
        );

        // When: client requests invalid dimensions.
        let invalid_dim = ferryx_rd_proto::StreamConfigurationRequest {
            request_id: 101,
            desired: ferryx_rd_proto::StreamConfiguration {
                width: 0,
                height: 1080,
                bitrate: 5_000_000,
                frames_per_second: 60,
            },
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamConfigRequest(invalid_dim)).unwrap();
        let reject_frame = tcp.read_frame().unwrap();
        let (header, payload) = decode_tcp_packet(&reject_frame);
        assert_eq!(header.packet_type, PacketType::Control);
        match ControlMessage::decode(payload).unwrap() {
            ControlMessage::StreamConfigReject(rej) => {
                assert_eq!(rej.request_id, 101);
                assert_eq!(
                    rej.reason,
                    StreamConfigurationErrorCode::UnsupportedDimensions
                );
            }
            other => panic!("expected reject, got {other:?}"),
        }

        // When: client requests invalid fps.
        let invalid_fps = ferryx_rd_proto::StreamConfigurationRequest {
            request_id: 102,
            desired: ferryx_rd_proto::StreamConfiguration {
                width: 1920,
                height: 1080,
                bitrate: 5_000_000,
                frames_per_second: 0,
            },
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamConfigRequest(invalid_fps)).unwrap();
        let reject_frame = tcp.read_frame().unwrap();
        let (_, payload) = decode_tcp_packet(&reject_frame);
        match ControlMessage::decode(payload).unwrap() {
            ControlMessage::StreamConfigReject(rej) => {
                assert_eq!(rej.request_id, 102);
                assert_eq!(rej.reason, StreamConfigurationErrorCode::UnsupportedFps);
            }
            other => panic!("expected reject, got {other:?}"),
        }

        // When: client requests valid configuration matching host display.
        let valid_req = ferryx_rd_proto::StreamConfigurationRequest {
            request_id: 103,
            desired: ferryx_rd_proto::StreamConfiguration {
                width: 640,
                height: 360,
                bitrate: 8_000_000,
                frames_per_second: 60,
            },
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamConfigRequest(valid_req)).unwrap();
        let resp_frame = tcp.read_frame().unwrap();
        let (_, payload) = decode_tcp_packet(&resp_frame);
        match ControlMessage::decode(payload).unwrap() {
            ControlMessage::StreamConfigResponse(resp) => {
                assert_eq!(resp.request_id, 103);
                assert_eq!(resp.active, valid_req.desired);
            }
            other => panic!("expected response, got {other:?}"),
        }

        // When: client requests different resolution, host applies bitrate but returns actual active geometry.
        let diff_dim = ferryx_rd_proto::StreamConfigurationRequest {
            request_id: 104,
            desired: ferryx_rd_proto::StreamConfiguration {
                width: 1920,
                height: 1080,
                bitrate: 10_000_000,
                frames_per_second: 60,
            },
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamConfigRequest(diff_dim)).unwrap();
        let resp_frame = tcp.read_frame().unwrap();
        let (_, payload) = decode_tcp_packet(&resp_frame);
        match ControlMessage::decode(payload).unwrap() {
            ControlMessage::StreamConfigResponse(resp) => {
                assert_eq!(resp.request_id, 104);
                assert_eq!(resp.active.width, 640);
                assert_eq!(resp.active.height, 360);
                assert_eq!(resp.active.bitrate, 10_000_000);
            }
            other => panic!("expected response, got {other:?}"),
        }

        // Then: host updated encoder with negotiated bitrates.
        assert_eq!(*bitrates.lock().unwrap(), vec![8_000_000, 10_000_000]);

        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
    }

    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TrackingMediaSource {
        started_count: Arc<AtomicUsize>,
    }

    struct TrackingMediaHandle;
    impl MediaHandle for TrackingMediaHandle {
        fn force_key_frame(&self) -> Result<(), SessionError> {
            Ok(())
        }
        fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
            Ok(())
        }
        fn stop(&mut self) {}
    }

    impl MediaSource for TrackingMediaSource {
        fn start_with_capabilities(
            &self,
            _sender: SyncSender<MediaEvent>,
            _peer: Capabilities,
        ) -> Result<Box<dyn MediaHandle>, SessionError> {
            self.started_count.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(TrackingMediaHandle))
        }
    }

    fn make_handshake_packet(pairing_id: &str, session_salt: [u8; 16]) -> Vec<u8> {
        let handshake = Handshake {
            name: "test-client".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: pairing_id.to_string(),
            session_salt,
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        packet
    }

    #[test]
    fn host_grants_preserve_legacy_owner_and_expiring_permissions() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        assert_eq!(
            store.authorization("legacy").unwrap(),
            (PairingTrust::Owner, None)
        );
        let permissions = GuestPermissions {
            keyboard: false,
            mouse: true,
            gamepad: false,
            clipboard: false,
            audio: false,
        };
        let trust = PairingTrust::GuestExpiring {
            expires_at_unix_ms: 123,
        };
        store
            .set_authorization("guest", trust, Some(permissions))
            .unwrap();
        let reloaded = PairingStore::new(directory.path().join("keys.json"));
        assert_eq!(
            reloaded.authorization("guest").unwrap(),
            (trust, Some(permissions))
        );
    }

    #[test]
    fn revoke_removes_pairing_grant() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        store
            .save(PairingRecord {
                id: "guest".into(),
                name: "guest".into(),
                key: [7; 32],
                added_at_unix_ms: 0,
            })
            .unwrap();
        let trust = PairingTrust::GuestExpiring {
            expires_at_unix_ms: u64::MAX,
        };
        store.set_authorization("guest", trust, None).unwrap();
        store
            .set_authorization("other", PairingTrust::Owner, None)
            .unwrap();
        assert_eq!(store.authorization("guest").unwrap(), (trust, None));

        assert!(store.revoke("guest").unwrap());
        let grants = store.read_grants().unwrap();
        assert!(!grants.contains_key("guest"));
        assert!(grants.contains_key("other"));
        assert!(store.load("guest").unwrap().is_none());

        // A grant without a key record is still cleaned up.
        assert!(!store.revoke("other").unwrap());
        assert!(store.read_grants().unwrap().is_empty());
    }

    #[test]
    fn expired_pairing_is_filtered_before_tls_acceptance() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        store
            .save(PairingRecord {
                id: "expired".into(),
                name: "expired guest".into(),
                key: [9; 32],
                added_at_unix_ms: 0,
            })
            .unwrap();
        store
            .set_authorization(
                "expired",
                PairingTrust::GuestExpiring {
                    expires_at_unix_ms: 1,
                },
                None,
            )
            .unwrap();
        let (consent, _) = mpsc::channel();
        let server = HostServer::bind_synthetic(test_config(store, consent), 0).unwrap();
        assert!(!server
            .current_psks()
            .unwrap()
            .iter()
            .any(|identity| identity.identity() == format!("{PAIRING_IDENTITY_PREFIX}expired")));
    }

    #[test]
    fn bootstrap_guest_once_ignores_owner_request_and_never_persists() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        let (consent, prompts) = mpsc::channel();
        let server = HostServer::bind_with_media(
            test_config(store.clone(), consent),
            Arc::new(TrackingMediaSource {
                started_count: Arc::new(AtomicUsize::new(0)),
            }),
        )
        .unwrap();
        let addr = server.tcp_addr().unwrap();
        let worker = thread::spawn(move || server.serve_n(1));
        let consent_worker = thread::spawn(move || {
            prompts
                .recv_timeout(Duration::from_secs(3))
                .unwrap()
                .approve_as(PairingTrust::GuestOnce)
        });
        let mut tcp = TlsPskClient::new(PskIdentity::bootstrap("12345678").unwrap())
            .unwrap()
            .connect(addr)
            .unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        send_tcp_packet(
            &mut tcp,
            PacketType::PairingRequest,
            &PairingRequest {
                name: "one time".into(),
            }
            .encode()
            .unwrap(),
        )
        .unwrap();
        let packet = tcp.read_frame().unwrap();
        let grant = PairingGrant::decode(split_packet(&packet).unwrap().1).unwrap();
        assert!(store.load_all().unwrap().is_empty());
        let handshake = Handshake {
            name: "one time".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::PAIRING_TRUST
                | Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: grant.pairing_id,
            session_salt: [7; 16],
        };
        send_tcp_packet(
            &mut tcp,
            PacketType::Handshake,
            &handshake.encode().unwrap(),
        )
        .unwrap();
        assert_eq!(
            split_packet(&tcp.read_frame().unwrap())
                .unwrap()
                .0
                .packet_type,
            PacketType::HandshakeAck
        );
        send_tcp_control(
            &mut tcp,
            ControlMessage::PairingTrustRequest(ferryx_rd_proto::PairingTrustRequest {
                trust: PairingTrust::Owner,
            }),
        )
        .unwrap();
        let packet = tcp.read_frame().unwrap();
        assert!(
            matches!(ControlMessage::decode(split_packet(&packet).unwrap().1).unwrap(), ControlMessage::PairingTrustGrant(g) if g.trust == PairingTrust::GuestOnce)
        );
        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        worker.join().unwrap().unwrap();
        consent_worker.join().unwrap();
        assert!(store.load_all().unwrap().is_empty());
    }

    /// What the host advertises to `pairing_id` connecting from `peer`, and whether it admitted
    /// that guest.
    fn admit_from(
        pairing_id: &str,
        peer: SocketAddr,
    ) -> (Option<Capabilities>, bool, Result<(), SessionError>) {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        let key = [42; 32];
        store
            .save(PairingRecord {
                id: pairing_id.into(),
                name: "viewer".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent, _) = mpsc::channel();
        let server = HostServer::bind_with_media(
            test_config(store, consent),
            Arc::new(TrackingMediaSource {
                started_count: Arc::new(AtomicUsize::new(0)),
            }),
        )
        .unwrap();
        let events = server.guest_registry().subscribe();
        let addr = server.tcp_addr().unwrap();
        let tls = TlsPskServer::new(server.current_psks().unwrap()).unwrap();
        let worker = thread::spawn(move || {
            let (socket, _) = server.tcp_listener.accept().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = tls.accept_stream_until(socket, deadline).unwrap();
            let watch = SessionWatch::new(server.session_stall_timeout);
            server.handle_connection(
                stream,
                peer,
                deadline,
                None,
                &watch,
                &PipelineSlot::default(),
            )
        });
        let mut tcp = TlsPskClient::new(PskIdentity::pairing(pairing_id, &key).unwrap())
            .unwrap()
            .connect(addr)
            .unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        // A refusing host may already have closed the connection.
        let _ = send_tcp_packet(
            &mut tcp,
            PacketType::Handshake,
            &Handshake {
                name: "viewer".into(),
                width: 0,
                height: 0,
                scale: 1.0,
                version: PROTOCOL_VERSION,
                capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
                pairing_id: pairing_id.into(),
                session_salt: [7; 16],
            }
            .encode()
            .unwrap(),
        );
        let advertised = tcp.read_frame().ok().map(|packet| {
            let (header, payload) = split_packet(&packet).unwrap();
            assert_eq!(header.packet_type, PacketType::HandshakeAck);
            Handshake::decode(payload).unwrap().capabilities
        });
        let _ = send_tcp_control(&mut tcp, ControlMessage::Disconnect);
        drop(tcp);
        let result = worker.join().unwrap();
        let admitted = events
            .try_iter()
            .any(|event| matches!(event, crate::guests::HostEvent::GuestConnected(_)));
        (advertised, admitted, result)
    }

    #[test]
    fn a_share_is_admitted_over_the_gateway_only_and_offered_no_direct_path() {
        let direct = [Capabilities::DIRECT_PATH, Capabilities::DIRECT_PATH_ECHO];
        let gateway: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let share = format!("{}grant", guests::SHARE_PAIRING_PREFIX);

        let (advertised, admitted, _) = admit_from(&share, gateway);
        assert!(admitted);
        let offered = advertised.unwrap();
        assert!(direct.iter().all(|&direct| !offered.contains(direct)));
        let (advertised, admitted, _) = admit_from("device", gateway);
        assert!(admitted);
        let offered = advertised.unwrap();
        assert!(direct.iter().all(|&direct| offered.contains(direct)));

        let lan: SocketAddr = "192.0.2.1:9".parse().unwrap();
        let (advertised, admitted, result) = admit_from(&share, lan);
        assert!(matches!(result, Err(SessionError::ShareRequiresRelay)));
        assert!(advertised.is_none() && !admitted);
        let (advertised, admitted, _) = admit_from("device", lan);
        assert!(advertised.is_some() && admitted);
    }

    #[test]
    fn negotiated_guest_controls_roundtrip_and_targeted_kick() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("keys.json"));
        let key = [42; 32];
        store
            .save(PairingRecord {
                id: "owner".into(),
                name: "Owner name".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent, _) = mpsc::channel();
        let server = HostServer::bind_with_media(
            test_config(store.clone(), consent),
            Arc::new(TrackingMediaSource {
                started_count: Arc::new(AtomicUsize::new(0)),
            }),
        )
        .unwrap();
        let registry = server.guest_registry();
        let events = registry.subscribe();
        let addr = server.tcp_addr().unwrap();
        let worker = thread::spawn(move || server.serve_n(1));
        let mut tcp = TlsPskClient::new(PskIdentity::pairing("owner", &key).unwrap())
            .unwrap()
            .connect(addr)
            .unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let handshake = Handshake {
            name: "not authoritative".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: host_guest_capabilities() | Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "owner".into(),
            session_salt: [7; 16],
        };
        send_tcp_packet(
            &mut tcp,
            PacketType::Handshake,
            &handshake.encode().unwrap(),
        )
        .unwrap();
        assert_eq!(
            split_packet(&tcp.read_frame().unwrap())
                .unwrap()
                .0
                .packet_type,
            PacketType::HandshakeAck
        );
        let read_control = |tcp: &mut ferryx_rd_net::TlsPskStream<TcpStream>| {
            let packet = tcp.read_frame().unwrap();
            ControlMessage::decode(split_packet(&packet).unwrap().1).unwrap()
        };
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::PairingTrustGrant(g) if g.trust == PairingTrust::Owner)
        );
        assert!(matches!(
            read_control(&mut tcp),
            ControlMessage::GuestPermissions(_)
        ));
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::ControlOwnerChanged(c) if c.is_you)
        );
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::HostStatus(s) if s.guest_names == vec!["Owner name"])
        );
        // MIC_UPLINK is part of the host's capabilities, so the guest learns at
        // once that the microphone is not granted (the default).
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::MicStatus(s) if !s.granted && s.active_guests == 0)
        );
        let guest = match events.recv_timeout(Duration::from_secs(3)).unwrap() {
            crate::guests::HostEvent::GuestConnected(g) => g,
            event => panic!("unexpected event {event:?}"),
        };
        send_tcp_control(
            &mut tcp,
            ControlMessage::RttPing(ferryx_rd_proto::RttProbe {
                timestamp_us: 123456,
            }),
        )
        .unwrap();
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::RttPong(p) if p.timestamp_us == 123456)
        );
        let permissions = GuestPermissions {
            keyboard: false,
            mouse: true,
            gamepad: false,
            clipboard: false,
            audio: false,
        };
        registry
            .set_guest_permissions("owner", permissions)
            .unwrap();
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::GuestPermissions(p) if p == permissions)
        );
        assert_eq!(store.authorization("owner").unwrap().1, Some(permissions));
        assert_eq!(
            host_guest_capabilities().contains(Capabilities::SECURE_ATTENTION),
            cfg!(target_os = "windows")
        );
        #[cfg(target_os = "windows")]
        {
            send_tcp_control(
                &mut tcp,
                ControlMessage::SecureAttentionRequest(ferryx_rd_proto::SecureAttentionRequest {
                    request_id: 17,
                }),
            )
            .unwrap();
            assert!(
                matches!(read_control(&mut tcp), ControlMessage::SecureAttentionResponse(r) if r.request_id == 17 && r.result == ferryx_rd_proto::SecureAttentionResult::Unsupported)
            );
        }
        assert!(registry.kick(&guest.id));
        assert!(
            matches!(read_control(&mut tcp), ControlMessage::SessionEnded(e) if e.reason == SessionEndReason::Kicked)
        );
        worker.join().unwrap().unwrap();
        assert!(registry.sessions().is_empty());
        assert!(store.load("owner").unwrap().is_some());
    }

    #[test]
    fn test_bootstrap_without_consent_handshake_rejected_with_no_capture_or_input() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key_a = [0x42; 32];
        store
            .save(PairingRecord {
                id: "PAIR_A".into(),
                name: "client-A".into(),
                key: key_a,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let media_starts = Arc::new(AtomicUsize::new(0));
        let server = HostServer::bind_with_media(
            config,
            Arc::new(TrackingMediaSource {
                started_count: Arc::clone(&media_starts),
            }),
        )
        .unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1));

        let client = TlsPskClient::new(PskIdentity::bootstrap("12345678").unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Transmit unauthenticated Control and InputEvent packets before handshake; host must refuse them
        let control_packet = {
            let mut p = PacketHeader::new(PacketType::Control, 0, 0, 0)
                .encode()
                .unwrap();
            p.extend_from_slice(&ControlMessage::Ping.encode().unwrap());
            p
        };
        tcp.write_frame(&control_packet).unwrap();

        let input_packet = {
            let event = InputEvent {
                event_type: ferryx_rd_proto::InputEventType::MouseMove,
                x: 100.0,
                y: 100.0,
                key_code: 0,
                modifiers: ferryx_rd_proto::Modifiers::empty(),
                scroll_dx: 0.0,
                scroll_dy: 0.0,
            };
            let mut p = PacketHeader::new(PacketType::InputEvent, 0, 0, 0)
                .encode()
                .unwrap();
            p.extend_from_slice(&event.encode().unwrap());
            p
        };
        tcp.write_frame(&input_packet).unwrap();

        let handshake_packet = make_handshake_packet("PAIR_A", [0x11; 16]);
        tcp.write_frame(&handshake_packet).unwrap();

        let read_result = tcp.read_frame();
        let _ = send_tcp_control(&mut tcp, ControlMessage::Disconnect);
        drop(tcp);
        let server_result = server_thread.join().unwrap();

        assert!(
            matches!(server_result, Err(SessionError::PreAuth)),
            "server must reject unconsented bootstrap handshake with PreAuth, got: {server_result:?}"
        );
        assert_eq!(
            media_starts.load(Ordering::SeqCst),
            0,
            "media capture must not start without consent"
        );
        if let Ok(frame) = read_result {
            let (hdr, _) = decode_tcp_packet(&frame);
            assert_ne!(
                hdr.packet_type,
                PacketType::HandshakeAck,
                "server must not send HandshakeAck for unconsented handshake"
            );
            assert_ne!(
                hdr.packet_type,
                PacketType::Control,
                "server must not send Control/InputAck for unauthenticated input"
            );
        }
    }

    #[test]
    fn test_bootstrap_consent_b_cannot_use_a() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key_a = [0x42; 32];
        store
            .save(PairingRecord {
                id: "PAIR_A".into(),
                name: "client-A".into(),
                key: key_a,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let media_starts = Arc::new(AtomicUsize::new(0));
        let server = HostServer::bind_with_media(
            config,
            Arc::new(TrackingMediaSource {
                started_count: Arc::clone(&media_starts),
            }),
        )
        .unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1));
        let consent_thread = thread::spawn(move || {
            let prompt: ConsentPrompt = consent_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(prompt.client_name, "client-B");
            prompt.approve();
        });

        let client = TlsPskClient::new(PskIdentity::bootstrap("12345678").unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let request = PairingRequest {
            name: "client-B".into(),
        };
        let mut req_packet = PacketHeader::new(PacketType::PairingRequest, 0, 0, 0)
            .encode()
            .unwrap();
        req_packet.extend_from_slice(&request.encode().unwrap());
        tcp.write_frame(&req_packet).unwrap();

        let grant_frame = tcp.read_frame().unwrap();
        let (grant_hdr, grant_payload) = decode_tcp_packet(&grant_frame);
        assert_eq!(grant_hdr.packet_type, PacketType::PairingGrant);
        let _grant = PairingGrant::decode(grant_payload).unwrap();
        consent_thread.join().unwrap();

        let handshake_packet = make_handshake_packet("PAIR_A", [0x22; 16]);
        tcp.write_frame(&handshake_packet).unwrap();

        let read_result = tcp.read_frame();
        let _ = send_tcp_control(&mut tcp, ControlMessage::Disconnect);
        drop(tcp);
        let server_result = server_thread.join().unwrap();

        assert!(
            matches!(server_result, Err(SessionError::IdentityMismatch)),
            "server must reject handshake with mismatched pairing ID with IdentityMismatch, got: {server_result:?}"
        );
        assert_eq!(
            media_starts.load(Ordering::SeqCst),
            0,
            "media capture must not start on mismatched ID"
        );
        if let Ok(frame) = read_result {
            let (hdr, _) = decode_tcp_packet(&frame);
            assert_ne!(
                hdr.packet_type,
                PacketType::HandshakeAck,
                "server must not send HandshakeAck for mismatched pairing ID"
            );
        }
    }

    #[test]
    fn test_bootstrap_normal_b_and_paired_a_work() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key_a = [0x42; 32];
        store
            .save(PairingRecord {
                id: "PAIR_A".into(),
                name: "client-A".into(),
                key: key_a,
                added_at_unix_ms: 0,
            })
            .unwrap();

        // Part 1: Normal B works over bootstrap TLS
        {
            let (consent_tx, consent_rx) = mpsc::channel();
            let config = test_config(store.clone(), consent_tx);
            let media_starts = Arc::new(AtomicUsize::new(0));
            let server = HostServer::bind_with_media(
                config,
                Arc::new(TrackingMediaSource {
                    started_count: Arc::clone(&media_starts),
                }),
            )
            .unwrap();
            let tcp_addr = server.tcp_addr().unwrap();
            let server_thread = thread::spawn(move || server.serve_n(1));
            let consent_thread = thread::spawn(move || {
                let prompt: ConsentPrompt =
                    consent_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                assert_eq!(prompt.client_name, "client-B");
                prompt.approve();
            });

            let client = TlsPskClient::new(PskIdentity::bootstrap("12345678").unwrap()).unwrap();
            let mut tcp = client.connect(tcp_addr).unwrap();
            tcp.ssl_stream()
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            let request = PairingRequest {
                name: "client-B".into(),
            };
            let mut req_packet = PacketHeader::new(PacketType::PairingRequest, 0, 0, 0)
                .encode()
                .unwrap();
            req_packet.extend_from_slice(&request.encode().unwrap());
            tcp.write_frame(&req_packet).unwrap();

            let grant_frame = tcp.read_frame().unwrap();
            let (grant_hdr, grant_payload) = decode_tcp_packet(&grant_frame);
            assert_eq!(grant_hdr.packet_type, PacketType::PairingGrant);
            let grant = PairingGrant::decode(grant_payload).unwrap();
            consent_thread.join().unwrap();

            let handshake_packet = make_handshake_packet(&grant.pairing_id, [0x33; 16]);
            tcp.write_frame(&handshake_packet).unwrap();

            let ack_frame = tcp.read_frame().unwrap();
            let (ack_hdr, _) = decode_tcp_packet(&ack_frame);
            assert_eq!(ack_hdr.packet_type, PacketType::HandshakeAck);
            assert_eq!(media_starts.load(Ordering::SeqCst), 1);

            send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
            assert!(server_thread.join().unwrap().is_ok());
        }

        // Part 2: Paired A works over pairing TLS
        {
            let (consent_tx, _consent_rx) = mpsc::channel();
            let config = test_config(store.clone(), consent_tx);
            let media_starts = Arc::new(AtomicUsize::new(0));
            let server = HostServer::bind_with_media(
                config,
                Arc::new(TrackingMediaSource {
                    started_count: Arc::clone(&media_starts),
                }),
            )
            .unwrap();
            let tcp_addr = server.tcp_addr().unwrap();
            let server_thread = thread::spawn(move || server.serve_n(1));

            let client =
                TlsPskClient::new(PskIdentity::pairing("PAIR_A", &key_a).unwrap()).unwrap();
            let mut tcp = client.connect(tcp_addr).unwrap();
            tcp.ssl_stream()
                .get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            let handshake_packet = make_handshake_packet("PAIR_A", [0x44; 16]);
            tcp.write_frame(&handshake_packet).unwrap();

            let ack_frame = tcp.read_frame().unwrap();
            let (ack_hdr, _) = decode_tcp_packet(&ack_frame);
            assert_eq!(ack_hdr.packet_type, PacketType::HandshakeAck);
            assert_eq!(media_starts.load(Ordering::SeqCst), 1);

            send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
            assert!(server_thread.join().unwrap().is_ok());
        }
    }

    #[test]
    fn test_bootstrap_authenticated_session_rejects_duplicate_handshake() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key_a = [0x42; 32];
        store
            .save(PairingRecord {
                id: "PAIR_A".into(),
                name: "client-A".into(),
                key: key_a,
                added_at_unix_ms: 0,
            })
            .unwrap();

        let (consent_tx, _consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let media_starts = Arc::new(AtomicUsize::new(0));
        let server = HostServer::bind_with_media(
            config,
            Arc::new(TrackingMediaSource {
                started_count: Arc::clone(&media_starts),
            }),
        )
        .unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1));

        let client = TlsPskClient::new(PskIdentity::pairing("PAIR_A", &key_a).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // 1. First Handshake: must succeed
        let handshake_packet = make_handshake_packet("PAIR_A", [0x55; 16]);
        tcp.write_frame(&handshake_packet).unwrap();
        let ack_frame = tcp.read_frame().unwrap();
        assert_eq!(
            decode_tcp_packet(&ack_frame).0.packet_type,
            PacketType::HandshakeAck
        );
        assert_eq!(media_starts.load(Ordering::SeqCst), 1);

        // 2. Second Handshake on authenticated session: must be rejected with error and closed
        let duplicate_handshake = make_handshake_packet("PAIR_A", [0x66; 16]);
        tcp.write_frame(&duplicate_handshake).unwrap();

        let read_second = tcp.read_frame();
        let _ = send_tcp_control(&mut tcp, ControlMessage::Disconnect);
        drop(tcp);
        let server_result = server_thread.join().unwrap();

        assert!(
            matches!(server_result, Err(SessionError::AlreadyAuthenticated)),
            "server must reject duplicate handshake with AlreadyAuthenticated, got: {server_result:?}"
        );
        assert_eq!(
            media_starts.load(Ordering::SeqCst),
            1,
            "media capture must not restart on duplicate handshake"
        );
        if let Ok(frame) = read_second {
            let (hdr, _) = decode_tcp_packet(&frame);
            assert_ne!(
                hdr.packet_type,
                PacketType::HandshakeAck,
                "server must not send HandshakeAck for duplicate handshake"
            );
        }
    }

    /// The idle accept loop's wake rate is set by this wait, so it must block for its whole
    /// timeout on an idle listener and return as soon as a connection is pending.
    #[cfg(any(unix, target_os = "windows"))]
    #[test]
    fn an_idle_listener_wait_blocks_until_timeout_and_wakes_on_a_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();

        let started = Instant::now();
        wait_for_connection(&listener, Duration::from_millis(600)).unwrap();
        let idle = started.elapsed();
        assert!(
            idle >= Duration::from_millis(500),
            "idle wait returned after {idle:?}"
        );

        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let started = Instant::now();
        wait_for_connection(&listener, Duration::from_secs(30)).unwrap();
        let woken = started.elapsed();
        assert!(
            woken < Duration::from_secs(5),
            "pending connection took {woken:?}"
        );
        assert!(listener.accept().is_ok());
    }

    #[test]
    fn test_serve_with_stop_exits_when_flag_set() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let (consent_tx, _consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let server = HostServer::bind(config).unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_with_stop(stop_clone));

        stop_server(&stop, tcp_addr);
        let result = server_thread.join().expect("server thread joined");
        assert!(result.is_ok());
    }

    #[test]
    fn test_udp_discover_peer_rejects_invalid_packets_and_fixes_endpoint() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let (consent_tx, _consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let server = HostServer::bind(config).unwrap();
        let host_udp_addr = server.udp_socket.local_addr().unwrap();

        let key = [0x77; 32];
        let salt = [0x88; 16];
        let prior_salt = [0x33; 16];

        // Independent client-send and host-receive cipher instances
        let mut client_c2h = DatagramCipher::derive(&key, &salt, Direction::ClientToHost).unwrap();
        let mut host_c2h = DatagramCipher::derive(&key, &salt, Direction::ClientToHost).unwrap();
        let mut host_h2c = DatagramCipher::derive(&key, &salt, Direction::HostToClient).unwrap();
        let mut client_h2c = DatagramCipher::derive(&key, &salt, Direction::HostToClient).unwrap();
        let mut prior_client_c2h =
            DatagramCipher::derive(&key, &prior_salt, Direction::ClientToHost).unwrap();

        let client_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_udp
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let client_addr = client_udp.local_addr().unwrap();

        let attacker_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        attacker_udp.set_nonblocking(true).unwrap();
        let attacker_addr = attacker_udp.local_addr().unwrap();

        let tcp_peer = client_addr; // Same IP: 127.0.0.1
        let mut udp_peer: Option<SocketAddr> = None;

        let mut peek_buf = [0_u8; 2048];
        let mut check_buf = [0_u8; 64];

        // Stage 1a: Plaintext 0xff probe from attacker must be consumed but NOT set udp_peer
        attacker_udp.send_to(&[0xff], host_udp_addr).unwrap();
        let (peek_len, peek_from) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, 1);
        assert_eq!(peek_from, attacker_addr);
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(udp_peer, None, "plaintext probe must not register endpoint");
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "plaintext probe must have been consumed from socket"
        );

        // Stage 1b: Short malformed packet (< 40 bytes)
        let malformed = [0x45, 0x52, 0x07, 0x00, 0x01, 0x02];
        attacker_udp.send_to(&malformed, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, malformed.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(udp_peer, None, "short packet must not register endpoint");
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "short packet must have been consumed from socket"
        );

        // Stage 1c: Packet encrypted with wrong key
        let wrong_key = [0x99; 32];
        let mut wrong_cipher =
            DatagramCipher::derive(&wrong_key, &salt, Direction::ClientToHost).unwrap();
        let ping_hdr = PacketHeader::new(PacketType::Ping, 0, 1000, 0);
        let wrong_packet = wrong_cipher.seal_datagram(&ping_hdr, &[]).unwrap();
        attacker_udp.send_to(&wrong_packet, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, wrong_packet.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer, None,
            "wrong-key packet must not register endpoint"
        );
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "wrong-key packet must have been consumed from socket"
        );

        // Stage 1d: Non-registration packet (valid encryption, but PacketType::InputEvent)
        let input_hdr = PacketHeader::new(PacketType::InputEvent, 1, 1000, 0);
        let non_reg_packet = client_c2h.seal_datagram(&input_hdr, &[]).unwrap();
        client_udp.send_to(&non_reg_packet, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, non_reg_packet.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer, None,
            "non-registration packet must not register endpoint"
        );
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "non-registration packet must have been consumed from socket"
        );

        // Stage 1e: Ping with non-empty payload
        let ping_payload_hdr = PacketHeader::new(PacketType::Ping, 2, 1000, 0);
        let payload_packet = client_c2h
            .seal_datagram(&ping_payload_hdr, &[1, 2, 3])
            .unwrap();
        client_udp.send_to(&payload_packet, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, payload_packet.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer, None,
            "ping with non-empty payload must not register endpoint"
        );
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "non-empty ping must have been consumed from socket"
        );

        // Stage 1f: Prior-session salt packet
        let prior_hdr = PacketHeader::new(PacketType::Ping, 0, 1000, 0);
        let prior_packet = prior_client_c2h.seal_datagram(&prior_hdr, &[]).unwrap();
        client_udp.send_to(&prior_packet, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, prior_packet.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer, None,
            "prior-session packet must not register endpoint"
        );
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "prior-session packet must have been consumed from socket"
        );

        // Stage 2: Genuine registration packet from legitimate client (sealed empty Ping)
        let reg_hdr = PacketHeader::new(PacketType::Ping, 3, 1000, 0);
        let reg_packet = client_c2h.seal_datagram(&reg_hdr, &[]).unwrap();
        client_udp.send_to(&reg_packet, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, reg_packet.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer,
            Some(client_addr),
            "valid registration must register legitimate client endpoint"
        );

        // Stage 3: Controlled frame delivery to registered valid socket
        let frame_hdr = PacketHeader::new(PacketType::FrameHeader, 1, 1000, 0);
        let frame_payload = b"controlled-test-frame-content";
        let sealed_frame = host_h2c.seal_datagram(&frame_hdr, frame_payload).unwrap();
        server
            .udp_socket
            .send_to(&sealed_frame, udp_peer.unwrap())
            .unwrap();

        let mut recv_buf = [0_u8; 1024];
        let (recv_len, from_addr) = client_udp.recv_from(&mut recv_buf).unwrap();
        assert_eq!(from_addr, host_udp_addr);
        let (opened_hdr, opened_payload) = client_h2c.open_datagram(&recv_buf[..recv_len]).unwrap();
        assert_eq!(opened_hdr.packet_type, PacketType::FrameHeader);
        assert_eq!(opened_payload, frame_payload);

        // Attacker received nothing
        let mut attacker_buf = [0_u8; 1024];
        assert!(
            matches!(attacker_udp.recv_from(&mut attacker_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
        );

        // Stage 4: Post-registration hijack attempt from attacker socket
        let hijack_hdr = PacketHeader::new(PacketType::Ping, 4, 1000, 0);
        let hijack_packet = client_c2h.seal_datagram(&hijack_hdr, &[]).unwrap();
        attacker_udp.send_to(&hijack_packet, host_udp_addr).unwrap();
        let (peek_len, _) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, hijack_packet.len());
        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer,
            Some(client_addr),
            "post-registration packet must NOT change registered endpoint"
        );
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "hijack packet must have been consumed from socket"
        );

        // Another frame sent still reaches legitimate client, not attacker
        let frame_hdr2 = PacketHeader::new(PacketType::FrameHeader, 2, 2000, 0);
        let sealed_frame2 = host_h2c.seal_datagram(&frame_hdr2, frame_payload).unwrap();
        server
            .udp_socket
            .send_to(&sealed_frame2, udp_peer.unwrap())
            .unwrap();

        let (recv_len2, _) = client_udp.recv_from(&mut recv_buf).unwrap();
        let (opened_hdr2, _) = client_h2c.open_datagram(&recv_buf[..recv_len2]).unwrap();
        assert_eq!(opened_hdr2.sequence, 2);
        assert!(
            matches!(attacker_udp.recv_from(&mut attacker_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock)
        );
    }

    #[test]
    fn test_udp_registration_rejects_prior_session_datagram() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let (consent_tx, _consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let server = HostServer::bind(config).unwrap();
        let host_udp_addr = server.udp_socket.local_addr().unwrap();

        let key = [0x77; 32];
        let current_salt = [0x88; 16];
        let prior_salt = [0x11; 16];

        // Independent client-send with prior salt and host-receive with current salt
        let mut prior_client_c2h =
            DatagramCipher::derive(&key, &prior_salt, Direction::ClientToHost).unwrap();
        let mut host_c2h =
            DatagramCipher::derive(&key, &current_salt, Direction::ClientToHost).unwrap();

        let client_udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_udp.set_nonblocking(true).unwrap();
        let client_addr = client_udp.local_addr().unwrap();

        let tcp_peer = client_addr;
        let mut udp_peer: Option<SocketAddr> = None;

        // Packet sealed with prior session's salt
        let reg_hdr = PacketHeader::new(PacketType::Ping, 0, 1000, 0);
        let prior_packet = prior_client_c2h.seal_datagram(&reg_hdr, &[]).unwrap();
        client_udp.send_to(&prior_packet, host_udp_addr).unwrap();

        // Prove packet arrived in host socket queue
        let mut peek_buf = [0_u8; 2048];
        let (peek_len, peek_from) = peek_datagram(&server.udp_socket, &mut peek_buf);
        assert_eq!(peek_len, prior_packet.len());
        assert_eq!(peek_from, client_addr);

        server
            .discover_udp_peer(tcp_peer, &mut udp_peer, Some(&mut host_c2h))
            .unwrap();
        assert_eq!(
            udp_peer, None,
            "datagram from prior session must not register endpoint"
        );

        // Prove packet was consumed and discarded by discover_udp_peer
        let mut check_buf = [0_u8; 64];
        assert!(
            matches!(server.udp_socket.recv_from(&mut check_buf), Err(ref e) if e.kind() == io::ErrorKind::WouldBlock),
            "prior-session packet must have been consumed from socket"
        );
    }

    #[test]
    fn test_udp_host_rejects_client_missing_authenticated_registration_capability() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x33; 32];
        store
            .save(PairingRecord {
                id: "PAIR_TEST".into(),
                name: "client-test".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();

        let (consent_tx, _consent_rx) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let media_starts = Arc::new(AtomicUsize::new(0));
        let server = HostServer::bind_with_media(
            config,
            Arc::new(TrackingMediaSource {
                started_count: Arc::clone(&media_starts),
            }),
        )
        .unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1));

        let client = TlsPskClient::new(PskIdentity::pairing("PAIR_TEST", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Client sends handshake with Capabilities::empty() (missing AUTHENTICATED_UDP_REGISTRATION)
        let handshake = Handshake {
            name: "test-client".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::empty(),
            pairing_id: "PAIR_TEST".into(),
            session_salt: [0x55; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();

        // Host must terminate without sending HandshakeAck and without starting media
        let read_res = tcp.read_frame();
        if let Ok(frame) = read_res {
            let (hdr, _) = decode_tcp_packet(&frame);
            assert_ne!(
                hdr.packet_type,
                PacketType::HandshakeAck,
                "host must NOT send HandshakeAck to client lacking authenticated UDP registration capability"
            );
        }
        let server_res = server_thread.join().unwrap();
        assert!(
            server_res.is_err(),
            "server must return error when client lacks capability"
        );
        assert_eq!(
            media_starts.load(Ordering::SeqCst),
            0,
            "media capture must NOT start when client lacks capability"
        );
    }

    #[test]
    fn test_watchdog_should_abort_truth_table() {
        let timeout = Duration::from_secs(30);

        // When finished is true, never abort regardless of idle duration
        assert!(!watchdog_should_abort(true, timeout, timeout));
        assert!(!watchdog_should_abort(
            true,
            timeout + Duration::from_secs(10),
            timeout
        ));
        assert!(!watchdog_should_abort(true, Duration::ZERO, timeout));

        // When not finished:
        // idle >= timeout triggers abort
        assert!(watchdog_should_abort(
            false,
            timeout + Duration::from_millis(1),
            timeout
        ));
        assert!(watchdog_should_abort(false, timeout, timeout));

        // idle < timeout does not trigger abort
        assert!(!watchdog_should_abort(
            false,
            timeout - Duration::from_millis(1),
            timeout
        ));
        assert!(!watchdog_should_abort(false, Duration::ZERO, timeout));
    }

    #[test]
    fn join_with_deadline_reaps_a_finished_worker() {
        let handle = thread::spawn(|| {});
        assert!(join_with_deadline(handle, Duration::from_secs(5)));
    }

    #[test]
    fn join_with_deadline_gives_up_on_a_wedged_worker() {
        // Session teardown must never wait indefinitely on the UDP sender. A
        // sender that never exits used to hold the join open, and because the
        // media pipeline was stopped after that join, its capture and encode
        // workers leaked and kept spinning at full CPU.
        let release = Arc::new(AtomicBool::new(false));
        let worker_release = Arc::clone(&release);
        let handle = thread::spawn(move || {
            while !worker_release.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
        });

        let started = Instant::now();
        assert!(!join_with_deadline(handle, Duration::from_millis(50)));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "teardown must not block on a wedged worker"
        );

        release.store(true, Ordering::Relaxed);
    }

    #[test]
    fn stop_pipeline_stops_a_registered_pipeline_exactly_once() {
        // The watchdog's only lever on a wedged session. The owning thread never
        // unwinds, so nothing it owns is dropped and the pipeline has to be
        // stopped from outside or its workers run forever.
        struct CountingHandle(Arc<AtomicUsize>);
        impl MediaHandle for CountingHandle {
            fn force_key_frame(&self) -> Result<(), SessionError> {
                Ok(())
            }
            fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
                Ok(())
            }
            fn stop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let stops = Arc::new(AtomicUsize::new(0));
        let slot: PipelineSlot = Arc::new(Mutex::new(None));
        assert!(!stop_pipeline(&slot), "an empty slot has nothing to stop");

        *slot.lock().unwrap() = Some(Box::new(CountingHandle(Arc::clone(&stops))));
        assert!(stop_pipeline(&slot));
        assert_eq!(stops.load(Ordering::Relaxed), 1);

        // Taking the handle out is what keeps the session thread from stopping
        // it a second time as its own teardown unwinds.
        assert!(!stop_pipeline(&slot));
        assert_eq!(stops.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_session_watch_lifecycle() {
        let timeout = Duration::from_secs(10);
        let watch = SessionWatch::new(timeout);

        // Fresh watch is not aborted and has timeout set
        assert!(!watch.is_aborted());
        assert_eq!(watch.timeout(), timeout);
        assert!(watch.idle(Instant::now()) < Duration::from_millis(50));

        // Simulate time advancing without a tick: idle grows
        let origin = Instant::now();
        let t1 = origin + Duration::from_secs(5);
        assert!(watch.idle(t1) >= Duration::from_secs(5));

        // tick pushes idle back down
        watch.tick(t1);
        assert!(watch.idle(t1) < Duration::from_millis(50));

        // abort flips is_aborted
        watch.abort();
        assert!(watch.is_aborted());
    }

    #[test]
    fn test_reprobe_output_if_missing() {
        let monitors_with_headless_focused: serde_json::Value = serde_json::json!([
            {"name": "HEADLESS-1", "focused": true},
            {"name": "DP-1", "focused": false}
        ]);
        let monitors_only_headless: serde_json::Value = serde_json::json!([
            {"name": "HEADLESS-1", "focused": true}
        ]);
        let monitors_healthy: serde_json::Value = serde_json::json!([
            {"name": "DP-1", "focused": false},
            {"name": "HDMI-A-2", "focused": true}
        ]);

        // 1. Pinned "HDMI-A-2" missing from a list where HEADLESS-1 is focused plus DP-1
        // -> returns DP-1, NOT HEADLESS-1
        assert_eq!(
            reprobe_output_if_missing(Some("HDMI-A-2"), Some(&monitors_with_headless_focused)),
            Some("DP-1".to_string())
        );

        // 2. Pinned missing, only HEADLESS-1 present -> returns HEADLESS-1
        assert_eq!(
            reprobe_output_if_missing(Some("HDMI-A-2"), Some(&monitors_only_headless)),
            Some("HEADLESS-1".to_string())
        );

        // 3. Pinned present -> unchanged
        assert_eq!(
            reprobe_output_if_missing(Some("HDMI-A-2"), Some(&monitors_healthy)),
            Some("HDMI-A-2".to_string())
        );

        // 4. monitors = None -> pinned unchanged
        assert_eq!(
            reprobe_output_if_missing(Some("HDMI-A-2"), None),
            Some("HDMI-A-2".to_string())
        );

        // 5. No pinned name falls back to focused monitor
        assert_eq!(
            reprobe_output_if_missing(None, Some(&monitors_healthy)),
            Some("HDMI-A-2".to_string())
        );
    }

    #[test]
    fn test_isolation_stalled_connection_does_not_block_subsequent_connection() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x5a; 32];
        store
            .save(PairingRecord {
                id: "client-b".into(),
                name: "fixture-b".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let mut server = HostServer::bind_synthetic(config, 100).unwrap();
        server.preauth_timeout = Duration::from_secs(30);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let tcp_addr = server.tcp_addr().unwrap();
        let udp_addr = server.udp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_with_stop(stop_clone));

        // Connection A: connect raw TCP stream and send nothing (parks A in preauth read for up to 30s)
        let sock_a = TcpStream::connect(tcp_addr).unwrap();

        // Connection B: connect, complete TLS, handshake, and register UDP within a few seconds
        let client_b = TlsPskClient::new(PskIdentity::pairing("client-b", &key).unwrap()).unwrap();
        let mut tcp_b = client_b.connect(tcp_addr).unwrap();
        tcp_b
            .ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let salt = [0x44; 16];
        let handshake = Handshake {
            name: "client-b".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "client-b".into(),
            session_salt: salt,
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp_b.write_frame(&packet).unwrap();
        let ack = tcp_b.read_frame().unwrap();
        assert_eq!(
            decode_tcp_packet(&ack).0.packet_type,
            PacketType::HandshakeAck
        );

        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut c2h = DatagramCipher::derive(&key, &salt, Direction::ClientToHost).unwrap();
        let reg = c2h
            .seal_datagram(&PacketHeader::new(PacketType::Ping, 0, 0, 0), &[])
            .unwrap();
        udp.send_to(&reg, udp_addr).unwrap();

        let mut receive = DatagramCipher::derive(&key, &salt, Direction::HostToClient).unwrap();
        let mut buffer = [0_u8; 2048];
        // The synthetic source interleaves video frames with its pings, so the
        // proof is any datagram that authenticates with this session's key.
        let media_deadline = Instant::now() + Duration::from_secs(3);
        let mut received = false;
        while Instant::now() < media_deadline {
            let Ok((length, _)) = udp.recv_from(&mut buffer) else {
                break;
            };
            if receive.open_datagram(&buffer[..length]).is_ok() {
                received = true;
                break;
            }
        }
        assert!(
            received,
            "a second client must receive host media while a stalled peer holds its own session"
        );

        // Teardown
        let _ = send_tcp_control(&mut tcp_b, ControlMessage::Disconnect);
        drop(tcp_b);
        drop(sock_a);
        stop_server(&stop, tcp_addr);
        let _ = server_thread.join();
    }

    #[test]
    fn test_watchdog_aborts_stalled_session() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x7b; 32];
        store
            .save(PairingRecord {
                id: "stalled-client".into(),
                name: "fixture-stall".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let mut server = HostServer::bind_synthetic(config, 100).unwrap();
        prepare_admission_input(&mut server);
        let tcp_addr = server.tcp_addr().unwrap();

        // The client's TLS handshake only completes once the server side accepts,
        // so both sides must run concurrently: the server drives accept and the
        // session on its own thread, never on the thread that owns the client.
        let (session_tx, session_rx) = mpsc::channel();
        let server_thread = thread::spawn(move || {
            let (server_tcp, peer) = server.tcp_listener.accept().unwrap();
            server_tcp.set_nodelay(true).unwrap();
            let tls_server = TlsPskServer::new(server.current_psks().unwrap()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = tls_server
                .accept_stream_until(server_tcp, deadline)
                .unwrap();
            let watch = Arc::new(SessionWatch::new(Duration::from_secs(30)));
            let handler_watch = Arc::clone(&watch);
            let (result_tx, result_rx) = mpsc::channel();
            let handler = thread::spawn(move || {
                let result = server.handle_connection(
                    stream,
                    peer,
                    deadline,
                    None,
                    &handler_watch,
                    &PipelineSlot::default(),
                );
                let _ = result_tx.send(result);
            });
            session_tx.send((watch, result_rx, handler)).unwrap();
        });

        let client =
            TlsPskClient::new(PskIdentity::pairing("stalled-client", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        tcp.ssl_stream()
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (watch, handler_result, handler_thread) =
            session_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        // Authenticate the session
        let salt = [0x99; 16];
        let handshake = Handshake {
            name: "stalled-client".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION,
            pairing_id: "stalled-client".into(),
            session_salt: salt,
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();
        let ack = tcp.read_frame().unwrap();
        assert_eq!(
            decode_tcp_packet(&ack).0.packet_type,
            PacketType::HandshakeAck
        );

        // Session is live. Now call watch.abort()
        watch.abort();

        // Assert handler returns Ok within bounded time
        let handler_res = handler_result
            .recv_timeout(Duration::from_secs(5))
            .expect("session handler must return once the watch is aborted");
        assert!(handler_res.is_ok());
        let _ = handler_thread.join();

        // And client observes socket closure within bounded poll
        tcp.ssl_stream_mut()
            .get_mut()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let _ = server_thread.join();
        let poll_deadline = Instant::now() + Duration::from_secs(3);
        let mut closed = false;
        let mut buf = [0_u8; 128];
        use std::io::Read;
        while Instant::now() < poll_deadline {
            match tcp.ssl_stream_mut().read(&mut buf) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Err(ref e)
                    if e.kind() == io::ErrorKind::ConnectionReset
                        || e.kind() == io::ErrorKind::BrokenPipe
                        || e.kind() == io::ErrorKind::UnexpectedEof =>
                {
                    closed = true;
                    break;
                }
                Err(ref e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(_) => {
                    closed = true;
                    break;
                }
                Ok(_) => {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        assert!(closed, "client must observe socket closure after abort");
    }

    #[test]
    fn policy_and_display_list_sent_after_stream_options_handshake() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x88; 32];
        store
            .save(PairingRecord {
                id: "policy-test".into(),
                name: "client-options".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let config = test_config(store, consent_tx);
        let server = HostServer::bind_synthetic(config, 10).unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client = TlsPskClient::new(PskIdentity::pairing("policy-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "client-options".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION
                | Capabilities::STREAM_OPTIONS,
            pairing_id: "policy-test".into(),
            session_salt: [0x51; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();

        // Expect HandshakeAck
        let ack_frame = tcp.read_frame().unwrap();
        let (hdr, payload) = decode_tcp_packet(&ack_frame);
        assert_eq!(hdr.packet_type, PacketType::HandshakeAck);
        let ack = Handshake::decode(payload).unwrap();
        assert!(ack.capabilities.contains(Capabilities::STREAM_OPTIONS));

        // Expect HostPolicy
        let policy_frame = tcp.read_frame().unwrap();
        let (hdr, payload) = decode_tcp_packet(&policy_frame);
        assert_eq!(hdr.packet_type, PacketType::Control);
        let policy_msg = ControlMessage::decode(payload).unwrap();
        assert_eq!(
            policy_msg,
            ControlMessage::HostPolicy(HostPolicy {
                allow_input: true,
                allow_clipboard: false,
            })
        );

        // Expect HostDisplayList
        let displays_frame = tcp.read_frame().unwrap();
        let (hdr, payload) = decode_tcp_packet(&displays_frame);
        assert_eq!(hdr.packet_type, PacketType::Control);
        let displays_msg = ControlMessage::decode(payload).unwrap();
        match displays_msg {
            ControlMessage::HostDisplayList(list) => {
                assert!(!list.displays.is_empty());
                assert_eq!(list.displays[0].index, 0);
                assert!(list.displays[0].primary);
            }
            other => panic!("expected HostDisplayList, got {other:?}"),
        }

        let initial = tcp.read_frame().unwrap();
        assert!(
            matches!(ControlMessage::decode(decode_tcp_packet(&initial).1).unwrap(), ControlMessage::StreamOptionsActive(active) if active.codec == StreamCodecPreference::H264)
        );
        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
    }

    #[test]
    fn input_with_allow_input_false_is_not_injected_and_acked_error_code_2() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x99; 32];
        store
            .save(PairingRecord {
                id: "input-gate-test".into(),
                name: "client-gate".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let config = test_config(store, consent_tx);
        config.allow_input.store(false, Ordering::SeqCst);
        let server = HostServer::bind_synthetic(config, 10).unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client =
            TlsPskClient::new(PskIdentity::pairing("input-gate-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "client-gate".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION
                | Capabilities::STREAM_OPTIONS,
            pairing_id: "input-gate-test".into(),
            session_salt: [0x52; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();

        // Read HandshakeAck, HostPolicy, HostDisplayList
        let _ack = tcp.read_frame().unwrap();
        let policy_frame = tcp.read_frame().unwrap();
        let (_, payload) = decode_tcp_packet(&policy_frame);
        assert_eq!(
            ControlMessage::decode(payload).unwrap(),
            ControlMessage::HostPolicy(HostPolicy {
                allow_input: false,
                allow_clipboard: false,
            })
        );
        let _displays = tcp.read_frame().unwrap();
        let initial = tcp.read_frame().unwrap();
        assert!(
            matches!(ControlMessage::decode(decode_tcp_packet(&initial).1).unwrap(), ControlMessage::StreamOptionsActive(active) if active.codec == StreamCodecPreference::H264)
        );

        // Send InputEvent
        let input_evt = InputEvent {
            event_type: ferryx_rd_proto::InputEventType::MouseMove,
            x: 0.5,
            y: 0.5,
            key_code: 0,
            modifiers: ferryx_rd_proto::Modifiers::empty(),
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let mut input_packet = PacketHeader::new(PacketType::InputEvent, 42, 0, 0)
            .encode()
            .unwrap();
        input_packet.extend_from_slice(&input_evt.encode().unwrap());
        tcp.write_frame(&input_packet).unwrap();

        // Expect InputAck with sequence 42, success false, error_code 2
        let ack_frame = tcp.read_frame().unwrap();
        let (hdr, payload) = decode_tcp_packet(&ack_frame);
        assert_eq!(hdr.packet_type, PacketType::Control);
        assert_eq!(
            ControlMessage::decode(payload).unwrap(),
            ControlMessage::InputAck(InputAckMessage {
                sequence: 42,
                success: false,
                error_code: 2,
            })
        );

        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
    }

    #[test]
    fn initial_bitrate_scales_with_pixels_rate_and_codec_but_respects_cap() {
        assert_eq!(
            starting_bitrate(3840, 2160, 60, StreamCodecPreference::Hevc, 100_000_000),
            49_766_400
        );
        assert_eq!(
            starting_bitrate(1920, 1080, 60, StreamCodecPreference::H264, 100_000_000),
            20_736_000
        );
        assert_eq!(
            starting_bitrate(3840, 2160, 60, StreamCodecPreference::Hevc, 8_000_000),
            8_000_000
        );
        assert_eq!(
            starting_bitrate(
                u32::MAX,
                u32::MAX,
                240,
                StreamCodecPreference::Hevc,
                100_000_000
            ),
            100_000_000
        );
    }

    #[test]
    fn validate_stream_options_accepts_valid_request() {
        let displays = vec![HostDisplay {
            index: 0,
            width: 1920,
            height: 1080,
            primary: true,
            name: "Display 1".to_string(),
        }];
        let request = StreamOptionsRequest {
            request_id: 1,
            scale_permille: 1000,
            fps: 60,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate: 10_000_000,
        };
        assert!(validate_stream_options(&request, &displays).is_ok());
    }

    #[test]
    fn validate_stream_options_rejects_fps_zero() {
        let displays = vec![HostDisplay {
            index: 0,
            width: 1920,
            height: 1080,
            primary: true,
            name: "Display 1".to_string(),
        }];
        let request = StreamOptionsRequest {
            request_id: 1,
            scale_permille: 1000,
            fps: 0,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate: 10_000_000,
        };
        let err = validate_stream_options(&request, &displays).unwrap_err();
        assert_eq!(err.0, StreamConfigurationErrorCode::UnsupportedFps);
        assert!(!err.1.is_empty());
    }

    #[test]
    fn validate_stream_options_rejects_scale_zero() {
        let displays = vec![HostDisplay {
            index: 0,
            width: 1920,
            height: 1080,
            primary: true,
            name: "Display 1".to_string(),
        }];
        let request = StreamOptionsRequest {
            request_id: 1,
            scale_permille: 0,
            fps: 60,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate: 10_000_000,
        };
        let err = validate_stream_options(&request, &displays).unwrap_err();
        assert_eq!(err.0, StreamConfigurationErrorCode::UnsupportedDimensions);
        assert!(!err.1.is_empty());
    }

    #[test]
    fn validate_stream_options_rejects_scale_1001() {
        let displays = vec![HostDisplay {
            index: 0,
            width: 1920,
            height: 1080,
            primary: true,
            name: "Display 1".to_string(),
        }];
        let request = StreamOptionsRequest {
            request_id: 1,
            scale_permille: 1001,
            fps: 60,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate: 10_000_000,
        };
        let err = validate_stream_options(&request, &displays).unwrap_err();
        assert_eq!(err.0, StreamConfigurationErrorCode::UnsupportedDimensions);
        assert!(!err.1.is_empty());
    }

    #[test]
    fn validate_stream_options_rejects_display_index_out_of_range() {
        let displays = vec![HostDisplay {
            index: 0,
            width: 1920,
            height: 1080,
            primary: true,
            name: "Display 1".to_string(),
        }];
        let request = StreamOptionsRequest {
            request_id: 1,
            scale_permille: 1000,
            fps: 60,
            codec: StreamCodecPreference::Auto,
            display_index: 1,
            bitrate: 10_000_000,
        };
        let err = validate_stream_options(&request, &displays).unwrap_err();
        assert_eq!(err.0, StreamConfigurationErrorCode::InvalidRequest);
        assert!(validate_stream_options(&request, &[]).is_err());
    }

    #[test]
    fn downscale_bgra_nearest_halves_dimensions() {
        let sw = 4;
        let sh = 4;
        let dw = 2;
        let dh = 2;
        // Create 4x4 image with 4 distinct colored 2x2 quadrants
        // Top-left: Red (255, 0, 0, 255)
        // Top-right: Green (0, 255, 0, 255)
        // Bottom-left: Blue (0, 0, 255, 255)
        // Bottom-right: White (255, 255, 255, 255)
        let mut src = vec![0u8; (sw * sh * 4) as usize];
        for y in 0..sh {
            for x in 0..sw {
                let idx = ((y * sw + x) * 4) as usize;
                let color = match (x < 2, y < 2) {
                    (true, true) => [0, 0, 255, 255], // Red in BGRA: B=0, G=0, R=255, A=255
                    (false, true) => [0, 255, 0, 255], // Green in BGRA: B=0, G=255, R=0, A=255
                    (true, false) => [255, 0, 0, 255], // Blue in BGRA: B=255, G=0, R=0, A=255
                    (false, false) => [255, 255, 255, 255], // White in BGRA
                };
                src[idx..idx + 4].copy_from_slice(&color);
            }
        }

        let dst = downscale_bgra_nearest(&src, (sw * 4) as usize, sw, sh, dw, dh);
        assert_eq!(dst.len(), (dw * dh * 4) as usize);

        // Pixel (0,0) sampled from (0,0) -> Red
        assert_eq!(&dst[0..4], &[0, 0, 255, 255]);
        // Pixel (1,0) sampled from (2,0) -> Green
        assert_eq!(&dst[4..8], &[0, 255, 0, 255]);
        // Pixel (0,1) sampled from (0,2) -> Blue
        assert_eq!(&dst[8..12], &[255, 0, 0, 255]);
        // Pixel (1,1) sampled from (2,2) -> White
        assert_eq!(&dst[12..16], &[255, 255, 255, 255]);
    }

    #[test]
    fn downscale_bgra_nearest_matches_reference_for_padded_and_non_divisible_dims() {
        let (sw, sh, dw, dh) = (19u32, 13u32, 7u32, 5u32);
        let src_stride = (sw as usize) * 4 + 12;
        let mut src = vec![0xEE_u8; src_stride * (sh as usize)];
        for y in 0..sh as usize {
            for x in 0..sw as usize {
                let off = y * src_stride + x * 4;
                src[off] = (x * 13 % 251) as u8;
                src[off + 1] = (y * 17 % 251) as u8;
                src[off + 2] = ((x + y) * 7 % 251) as u8;
                src[off + 3] = 255;
            }
        }
        let dst = downscale_bgra_nearest(&src, src_stride, sw, sh, dw, dh);
        assert_eq!(dst.len(), (dw * dh * 4) as usize);
        for dy in 0..dh {
            let sy = ((dy as u64) * (sh as u64) / (dh as u64)) as usize;
            for dx in 0..dw {
                let sx = ((dx as u64) * (sw as u64) / (dw as u64)) as usize;
                let expected = &src[sy * src_stride + sx * 4..sy * src_stride + sx * 4 + 4];
                let got_off = ((dy * dw + dx) * 4) as usize;
                assert_eq!(&dst[got_off..got_off + 4], expected);
            }
        }
        assert!(downscale_bgra_nearest(&src, src_stride, sw, sh, 0, dh).is_empty());
    }

    #[test]
    fn bgra_to_nv12_into_averages_2x2_chroma_and_reuses_buffer() {
        // 4x4 frame with padded stride where even and odd rows have distinct colors
        // so 2x2 chroma averaging (instead of odd-row overwrite) is verified.
        let (w, h) = (4u32, 4u32);
        let stride = (w as usize) * 4 + 8;
        let mut bgra = vec![0x99_u8; stride * (h as usize)];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                // Row 0,2: pure blue (B=255, G=0, R=0); Row 1,3: pure red (B=0, G=0, R=255)
                let (b, g, r) = if y % 2 == 0 { (255, 0, 0) } else { (0, 0, 255) };
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 0; // alpha ignored
            }
        }

        let mut nv12 = Vec::new();
        bgra_to_nv12_into(w, h, &bgra, stride, &mut nv12).unwrap();
        let ptr = nv12.as_ptr();
        assert_eq!(nv12.len(), (w * h * 3 / 2) as usize);

        // Reference BT.601 full-range Y:
        // Blue: (29 * 255 + 128) >> 8 = 29; Red: (77 * 255 + 128) >> 8 = 77.
        assert_eq!(nv12[0], 29);
        assert_eq!(nv12[w as usize], 77);
        // 2x2 average of 2 blue + 2 red pixels => r_avg = 128, g_avg = 0, b_avg = 128.
        let expected_u = (128 + ((-43 * 128 + 128 * 128 + 128) >> 8)).clamp(0, 255) as u8;
        let expected_v = (128 + ((128 * 128 - 21 * 128 + 128) >> 8)).clamp(0, 255) as u8;
        let uv_start = (w * h) as usize;
        assert_eq!(nv12[uv_start], expected_u);
        assert_eq!(nv12[uv_start + 1], expected_v);

        // Second call reuses the exact same heap allocation without reallocating.
        bgra_to_nv12_into(w, h, &bgra, stride, &mut nv12).unwrap();
        assert_eq!(nv12.as_ptr(), ptr);

        // Odd or zero dimensions and short buffers are rejected.
        assert!(bgra_to_nv12_into(3, 4, &bgra, stride, &mut nv12).is_err());
        assert!(bgra_to_nv12_into(4, 3, &bgra, stride, &mut nv12).is_err());
        assert!(bgra_to_nv12_into(0, 4, &bgra, stride, &mut nv12).is_err());
        assert!(bgra_to_nv12_into(4, 4, &bgra[..8], stride, &mut nv12).is_err());
    }

    #[test]
    fn bgra_to_nv12_dirty_rects_matches_full_frame_byte_for_byte() {
        let (w, h) = (64u32, 48u32);
        let stride = (w as usize) * 4 + 16;
        let mut bgra: Vec<u8> = (0..stride * (h as usize))
            .map(|i| ((i * 19 + 5) % 256) as u8)
            .collect();

        let mut incremental = Vec::new();
        // First frame (same_dims = false) must fall back to full conversion.
        assert!(!bgra_to_nv12_dirty_rects(
            w,
            h,
            &bgra,
            stride,
            &mut incremental,
            &[(3, 5, 7, 9)],
            false,
            false
        )
        .unwrap());

        // Mutate two odd-aligned dirty rects in the BGRA frame.
        let rects = [(3u32, 5u32, 9u32, 7u32), (41u32, 29u32, 11u32, 9u32)];
        for &(rx, ry, rw, rh) in &rects {
            for y in ry..ry + rh {
                for x in rx..rx + rw {
                    let off = (y as usize) * stride + (x as usize) * 4;
                    bgra[off] = bgra[off].wrapping_add(73);
                    bgra[off + 1] = bgra[off + 1].wrapping_add(41);
                    bgra[off + 2] = bgra[off + 2].wrapping_add(119);
                }
            }
        }

        // Incremental dirty-rect update must take the fast path and match full-frame byte-for-byte.
        assert!(bgra_to_nv12_dirty_rects(
            w,
            h,
            &bgra,
            stride,
            &mut incremental,
            &rects,
            false,
            true
        )
        .unwrap());

        let mut full = Vec::new();
        bgra_to_nv12_into(w, h, &bgra, stride, &mut full).unwrap();
        assert_eq!(incremental, full);

        // Move regions or >50% damage force a clean full-frame fallback.
        assert!(!bgra_to_nv12_dirty_rects(
            w,
            h,
            &bgra,
            stride,
            &mut incremental,
            &rects,
            true,
            true
        )
        .unwrap());
        assert!(!bgra_to_nv12_dirty_rects(
            w,
            h,
            &bgra,
            stride,
            &mut incremental,
            &[(0, 0, w, h)],
            false,
            true
        )
        .unwrap());
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_nv12_dirty_rects_and_downscale_4k() {
        let (w, h) = (3840u32, 2160u32);
        let stride = (w as usize) * 4;
        let bgra: Vec<u8> = (0..stride * (h as usize))
            .map(|i| (i.wrapping_mul(29) & 0xFF) as u8)
            .collect();
        let mut nv12 = Vec::new();
        bgra_to_nv12_into(w, h, &bgra, stride, &mut nv12).unwrap();

        let iters = 20;
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            bgra_to_nv12_into(w, h, &bgra, stride, &mut nv12).unwrap();
            std::hint::black_box(&nv12);
        }
        let full_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;

        // 2% dirty rect (~544x306 on 4K)
        let dirty = [(100u32, 100u32, 544u32, 306u32)];
        let dirty_iters = 200;
        let t1 = std::time::Instant::now();
        for _ in 0..dirty_iters {
            let used =
                bgra_to_nv12_dirty_rects(w, h, &bgra, stride, &mut nv12, &dirty, false, true)
                    .unwrap();
            debug_assert!(used);
            std::hint::black_box(&nv12);
        }
        let dirty_ms = t1.elapsed().as_secs_f64() * 1000.0 / dirty_iters as f64;

        let downscale_iters = 20;
        let t2 = std::time::Instant::now();
        for _ in 0..downscale_iters {
            let scaled = downscale_bgra_nearest(&bgra, stride, w, h, 1920, 1080);
            std::hint::black_box(&scaled);
            crate::buffer_pool::bgra_buffer_pool().recycle(scaled);
        }
        let downscale_ms = t2.elapsed().as_secs_f64() * 1000.0 / downscale_iters as f64;

        eprintln!(
            "10WH_BENCH nv12_4k_full_ms={full_ms:.3} nv12_4k_dirty2pct_ms={dirty_ms:.4} dirty_speedup={:.1}x downscale_4k_to_1080p_ms={downscale_ms:.3}",
            full_ms / dirty_ms
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failure_during_replacement_is_recovered_once_the_replacement_settles() {
        // The active pipeline dies while its replacement is still starting.
        let mut deferred = DeferredMacChanges::default();
        assert!(!deferred.take_media_failure(true, true));
        assert!(!deferred.take_media_failure(true, false));
        // The replacement fails too: the earlier failure must start a recovery, once.
        assert!(deferred.take_media_failure(false, false));
        assert!(!deferred.take_media_failure(false, false));
        // A replacement that takes over makes the old failure moot.
        assert!(!deferred.take_media_failure(true, true));
        deferred.replaced();
        assert!(!deferred.take_media_failure(false, false));
    }

    #[test]
    fn stream_options_request_restarts_pipeline_and_replies_active() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x77; 32];
        store
            .save(PairingRecord {
                id: "restart-test".into(),
                name: "client-restart".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let mut config = test_config(store, consent_tx);
        config.display.pixel_width = 1920;
        config.display.pixel_height = 1080;
        let server = HostServer::bind_synthetic(config, 100).unwrap();
        let starts = server
            .synthetic_starts
            .clone()
            .expect("synthetic start counter");
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client =
            TlsPskClient::new(PskIdentity::pairing("restart-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "client-restart".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION
                | Capabilities::STREAM_OPTIONS,
            pairing_id: "restart-test".into(),
            session_salt: [0x53; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();

        // Read HandshakeAck, HostPolicy, HostDisplayList
        let _ack = tcp.read_frame().unwrap();
        let _policy = tcp.read_frame().unwrap();
        let _displays = tcp.read_frame().unwrap();
        let initial = tcp.read_frame().unwrap();
        assert!(
            matches!(ControlMessage::decode(decode_tcp_packet(&initial).1).unwrap(), ControlMessage::StreamOptionsActive(active) if active.codec == StreamCodecPreference::H264)
        );

        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // Send StreamOptionsRequest with scale_permille = 500, fps = 30, codec = H264
        let request = StreamOptionsRequest {
            request_id: 101,
            scale_permille: 500,
            fps: 30,
            codec: StreamCodecPreference::H264,
            display_index: 0,
            bitrate: 0,
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamOptionsRequest(request)).unwrap();

        // Read response
        let resp_frame = tcp.read_frame().unwrap();
        let (hdr, payload) = decode_tcp_packet(&resp_frame);
        assert_eq!(hdr.packet_type, PacketType::Control);
        let resp_msg = ControlMessage::decode(payload).unwrap();
        match resp_msg {
            ControlMessage::StreamOptionsActive(active) => {
                assert_eq!(active.request_id, 101);
                assert_eq!(active.width, 960);
                assert_eq!(active.height, 540);
                assert_eq!(active.fps, 30);
                assert_eq!(active.codec, StreamCodecPreference::H264);
                assert_eq!(active.display_index, 0);
            }
            other => panic!("expected StreamOptionsActive, got {other:?}"),
        }

        // Verify start count is now 2
        assert_eq!(starts.load(Ordering::SeqCst), 2);

        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
    }

    /// Models a DXGI desktop duplication: one live holder per output, and a
    /// configurable start that fails so the restore path can be exercised.
    #[cfg(target_os = "windows")]
    struct ExclusiveSource {
        held: Arc<AtomicBool>,
        starts: Arc<AtomicUsize>,
        fail_start: Option<usize>,
    }

    #[cfg(target_os = "windows")]
    struct ExclusiveHandle(Arc<AtomicBool>);

    #[cfg(target_os = "windows")]
    impl MediaSource for ExclusiveSource {
        fn start_with_capabilities(
            &self,
            sender: SyncSender<MediaEvent>,
            _peer: Capabilities,
        ) -> Result<Box<dyn MediaHandle>, SessionError> {
            let start = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            if Some(start) == self.fail_start || self.held.swap(true, Ordering::SeqCst) {
                return Err(SessionError::MediaStopped);
            }
            let now = Instant::now();
            let _ = sender.try_send(MediaEvent::Video(VideoFrame {
                data: vec![0, 0, 0, 3, 0x26, 0x01, 0],
                is_key_frame: true,
                capture_at: now,
                encode_started_at: now,
                encode_completed_at: now,
            }));
            Ok(Box::new(ExclusiveHandle(Arc::clone(&self.held))))
        }
    }

    #[cfg(target_os = "windows")]
    impl MediaHandle for ExclusiveHandle {
        fn force_key_frame(&self) -> Result<(), SessionError> {
            Ok(())
        }

        fn update_bitrate(&self, _bitrate: u32) -> Result<(), SessionError> {
            Ok(())
        }

        fn stop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    /// Runs one session against an exclusive source, sends a full-scale stream
    /// options request, and returns the reply plus how many starts happened.
    #[cfg(target_os = "windows")]
    fn restart_exclusive_source(fail_start: Option<usize>) -> (ControlMessage, usize, bool) {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x78; 32];
        store
            .save(PairingRecord {
                id: "exclusive-test".into(),
                name: "client-exclusive".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let mut config = test_config(store, consent_tx);
        config.display.pixel_width = 1920;
        config.display.pixel_height = 1080;
        let held = Arc::new(AtomicBool::new(false));
        let starts = Arc::new(AtomicUsize::new(0));
        let source = Arc::new(ExclusiveSource {
            held: Arc::clone(&held),
            starts: Arc::clone(&starts),
            fail_start,
        });
        let factory_source = Arc::clone(&source);
        let factory: RestartFactory =
            Arc::new(move |_restart| Arc::clone(&factory_source) as Arc<dyn MediaSource>);
        let server = HostServer::bind_with_media_advertising_and_factory(
            config,
            source,
            Some(factory),
            false,
        )
        .unwrap();
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client =
            TlsPskClient::new(PskIdentity::pairing("exclusive-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "client-exclusive".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION
                | Capabilities::STREAM_OPTIONS,
            pairing_id: "exclusive-test".into(),
            session_salt: [0x54; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();
        let _ack = tcp.read_frame().unwrap();
        let _policy = tcp.read_frame().unwrap();
        let _displays = tcp.read_frame().unwrap();
        let _initial = tcp.read_frame().unwrap();

        let request = StreamOptionsRequest {
            request_id: 202,
            scale_permille: 1000,
            fps: 60,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate: 0,
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamOptionsRequest(request)).unwrap();
        let reply = tcp.read_frame().unwrap();
        let reply = ControlMessage::decode(decode_tcp_packet(&reply).1).unwrap();
        let live = held.load(Ordering::SeqCst);
        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
        (reply, starts.load(Ordering::SeqCst), live)
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_restart_releases_exclusive_capture_before_starting_replacement() {
        // Given a source that, like DXGI duplication, refuses a second live holder.
        // When the client renegotiates stream options.
        let (reply, starts, live) = restart_exclusive_source(None);
        // Then the replacement starts on the released output instead of failing.
        assert!(
            matches!(reply, ControlMessage::StreamOptionsActive(ref active) if active.request_id == 202),
            "expected StreamOptionsActive, got {reply:?}"
        );
        assert_eq!(starts, 2);
        assert!(live);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_failed_restart_restores_the_previous_pipeline() {
        // Given the replacement start fails after the old pipeline was released.
        let (reply, starts, live) = restart_exclusive_source(Some(2));
        // Then the request is rejected and the previous configuration runs again.
        assert!(
            matches!(reply, ControlMessage::StreamConfigReject(ref reject) if reject.request_id == 202),
            "expected StreamConfigReject, got {reply:?}"
        );
        assert_eq!(starts, 3);
        assert!(live);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn stream_option_capabilities_follow_media_source() {
        let synthetic = SyntheticMediaSource {
            frame_count: 1,
            restart_starts: Arc::default(),
        };
        let windows = WindowsMediaSource {
            display_index: 0,
            fps: 60,
            width: 1920,
            height: 1080,
            bitrate: 10_000_000,
            codec: VideoCodec::H264,
            capture_audio: false,
            desktop_x: 0,
            desktop_y: 0,
        };

        assert!(synthetic.supports_cpu_scaling());
        assert!(synthetic.output_target().is_none());
        assert!(!windows.supports_cpu_scaling());
    }

    #[test]
    fn invalid_stream_options_keep_pipeline_running() {
        let directory = tempdir().unwrap();
        let store = PairingStore::new(directory.path().join("pairing-keys.json"));
        let key = [0x78; 32];
        store
            .save(PairingRecord {
                id: "invalid-opt-test".into(),
                name: "client-invalid".into(),
                key,
                added_at_unix_ms: 0,
            })
            .unwrap();
        let (consent_tx, _) = mpsc::channel();
        let mut config = test_config(store, consent_tx);
        config.display.pixel_width = 1920;
        config.display.pixel_height = 1080;
        let server = HostServer::bind_synthetic(config, 100).unwrap();
        let starts = server
            .synthetic_starts
            .clone()
            .expect("synthetic start counter");
        let tcp_addr = server.tcp_addr().unwrap();
        let server_thread = thread::spawn(move || server.serve_n(1).unwrap());

        let client =
            TlsPskClient::new(PskIdentity::pairing("invalid-opt-test", &key).unwrap()).unwrap();
        let mut tcp = client.connect(tcp_addr).unwrap();
        let handshake = Handshake {
            name: "client-invalid".into(),
            width: 0,
            height: 0,
            scale: 1.0,
            version: PROTOCOL_VERSION,
            capabilities: Capabilities::AUTHENTICATED_UDP_REGISTRATION
                | Capabilities::STREAM_OPTIONS,
            pairing_id: "invalid-opt-test".into(),
            session_salt: [0x54; 16],
        };
        let mut packet = PacketHeader::new(PacketType::Handshake, 0, 0, 0)
            .encode()
            .unwrap();
        packet.extend_from_slice(&handshake.encode().unwrap());
        tcp.write_frame(&packet).unwrap();

        // Read HandshakeAck, HostPolicy, HostDisplayList
        let _ack = tcp.read_frame().unwrap();
        let _policy = tcp.read_frame().unwrap();
        let _displays = tcp.read_frame().unwrap();
        let initial = tcp.read_frame().unwrap();
        assert!(
            matches!(ControlMessage::decode(decode_tcp_packet(&initial).1).unwrap(), ControlMessage::StreamOptionsActive(active) if active.codec == StreamCodecPreference::H264)
        );

        assert_eq!(starts.load(Ordering::SeqCst), 1);

        // Send invalid StreamOptionsRequest with fps = 0
        let request = StreamOptionsRequest {
            request_id: 202,
            scale_permille: 1000,
            fps: 0,
            codec: StreamCodecPreference::Auto,
            display_index: 0,
            bitrate: 0,
        };
        send_tcp_control(&mut tcp, ControlMessage::StreamOptionsRequest(request)).unwrap();

        // Expect StreamConfigReject
        let resp_frame = tcp.read_frame().unwrap();
        let (hdr, payload) = decode_tcp_packet(&resp_frame);
        assert_eq!(hdr.packet_type, PacketType::Control);
        let resp_msg = ControlMessage::decode(payload).unwrap();
        match resp_msg {
            ControlMessage::StreamConfigReject(reject) => {
                assert_eq!(reject.request_id, 202);
                assert_eq!(reject.reason, StreamConfigurationErrorCode::UnsupportedFps);
            }
            other => panic!("expected StreamConfigReject, got {other:?}"),
        }

        // Verify start count remains 1 (pipeline was not restarted)
        assert_eq!(starts.load(Ordering::SeqCst), 1);

        send_tcp_control(&mut tcp, ControlMessage::Disconnect).unwrap();
        server_thread.join().unwrap();
    }

    #[test]
    fn host_capabilities_advertise_unicode_wheel_chunked_clipboard_and_os() {
        let caps = host_guest_capabilities();
        assert!(caps.contains(Capabilities::CLIPBOARD_TEXT_CHUNK));
        assert!(caps.contains(Capabilities::UNICODE_TEXT));
        assert!(caps.contains(Capabilities::WHEEL_UNIT));
        assert!(caps.contains(Capabilities::current_host_os()));
        assert!(caps.host_os_name().is_some());
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    #[test]
    fn clipboard_text_chunk_reassembly_validates_utf8_bounds_and_order() {
        let mut assembly = ClipboardTextAssembly::default();
        let now = Instant::now();
        let text = "안녕하세요 🚀 ".repeat(12_000);
        assert!(text.len() > MAX_CLIPBOARD_TEXT_CHUNK_BYTES);
        let bytes = text.as_bytes();
        let mut last = None;
        for (idx, chunk) in bytes.chunks(MAX_CLIPBOARD_TEXT_CHUNK_BYTES).enumerate() {
            last = assembly
                .push(
                    ClipboardTextChunk {
                        transfer_id: 1,
                        total_bytes: bytes.len() as u32,
                        offset: (idx * MAX_CLIPBOARD_TEXT_CHUNK_BYTES) as u32,
                        utf8_bytes: chunk.to_vec(),
                    },
                    now,
                )
                .unwrap();
        }
        assert_eq!(last.as_deref(), Some(text.as_str()));

        // Reused transfer ID is rejected cleanly.
        assert!(assembly
            .push(
                ClipboardTextChunk {
                    transfer_id: 1,
                    total_bytes: 2,
                    offset: 0,
                    utf8_bytes: b"ok".to_vec(),
                },
                now,
            )
            .is_err());

        // Invalid UTF-8 on completion is rejected cleanly without crashing.
        assert!(assembly
            .push(
                ClipboardTextChunk {
                    transfer_id: 2,
                    total_bytes: 2,
                    offset: 0,
                    utf8_bytes: vec![0xFF, 0xFE],
                },
                now,
            )
            .is_err());

        // Interleaved transfer ID is rejected cleanly.
        assert!(assembly
            .push(
                ClipboardTextChunk {
                    transfer_id: 3,
                    total_bytes: 4,
                    offset: 0,
                    utf8_bytes: b"ab".to_vec(),
                },
                now,
            )
            .unwrap()
            .is_none());
        assert!(assembly
            .push(
                ClipboardTextChunk {
                    transfer_id: 4,
                    total_bytes: 4,
                    offset: 2,
                    utf8_bytes: b"cd".to_vec(),
                },
                now,
            )
            .is_err());
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    #[test]
    fn outgoing_clipboard_text_uses_legacy_for_small_and_chunks_for_capable_peer() {
        let host_caps = host_guest_capabilities();
        let legacy_peer = Capabilities::TEXT_CLIPBOARD_SYNC;
        let modern_peer = Capabilities::TEXT_CLIPBOARD_SYNC | Capabilities::CLIPBOARD_TEXT_CHUNK;
        let mut transfer_id = 0u32;

        // Small text (<= 4096) always uses legacy ClipboardSyncUpdate for backward compat.
        let small = "hello".repeat(100);
        let msgs =
            encode_outgoing_clipboard_text(small.clone(), modern_peer, host_caps, &mut transfer_id)
                .unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], ControlMessage::ClipboardSyncUpdate(u) if u.text == small));
        assert_eq!(transfer_id, 0);

        // Large text (> 4096) is dropped for legacy peer without CLIPBOARD_TEXT_CHUNK.
        let large = "한".repeat(30_000); // 90,000 bytes (> 64 KiB -> 2 chunks)
        let dropped =
            encode_outgoing_clipboard_text(large.clone(), legacy_peer, host_caps, &mut transfer_id)
                .unwrap();
        assert!(dropped.is_empty());
        assert_eq!(transfer_id, 0);

        // Large text (> 4096) is chunked into 64 KiB ClipboardTextChunk messages for modern peer.
        let chunked =
            encode_outgoing_clipboard_text(large.clone(), modern_peer, host_caps, &mut transfer_id)
                .unwrap();
        assert_eq!(transfer_id, 1);
        assert_eq!(chunked.len(), 2);
        let mut assembly = ClipboardTextAssembly::default();
        let now = Instant::now();
        let mut reassembled = None;
        for msg in chunked {
            match msg {
                ControlMessage::ClipboardTextChunk(c) => {
                    reassembled = assembly.push(c, now).unwrap();
                }
                other => panic!("expected ClipboardTextChunk, got {other:?}"),
            }
        }
        assert_eq!(reassembled.as_deref(), Some(large.as_str()));
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    #[test]
    fn copy_or_cut_keystroke_schedules_fast_clipboard_polls() {
        let cmd_c = InputEvent {
            event_type: ferryx_rd_proto::InputEventType::KeyDown,
            x: 0.0,
            y: 0.0,
            key_code: 8,
            modifiers: ferryx_rd_proto::Modifiers::COMMAND,
            scroll_dx: 0.0,
            scroll_dy: 0.0,
        };
        let ctrl_x = InputEvent {
            key_code: 7,
            modifiers: ferryx_rd_proto::Modifiers::CONTROL,
            ..cmd_c
        };
        let plain_c = InputEvent {
            modifiers: ferryx_rd_proto::Modifiers::empty(),
            ..cmd_c
        };
        assert!(is_copy_or_cut_keystroke(&cmd_c));
        assert!(is_copy_or_cut_keystroke(&ctrl_x));
        assert!(!is_copy_or_cut_keystroke(&plain_c));

        let t0 = Instant::now();
        let normal = Duration::from_millis(500);
        let mut schedule = ClipboardPollSchedule::new(t0);
        assert!(schedule.take_text_due(t0, normal));
        assert!(!schedule.take_text_due(t0 + Duration::from_millis(60), normal));

        schedule.schedule_fast_polls(t0 + Duration::from_millis(10));
        assert!(!schedule.take_text_due(t0 + Duration::from_millis(69), normal));
        assert!(schedule.take_text_due(t0 + Duration::from_millis(70), normal));
        assert!(!schedule.take_text_due(t0 + Duration::from_millis(189), normal));
        assert!(schedule.take_text_due(t0 + Duration::from_millis(190), normal));
        // Back to normal 500ms cadence after the two fast polls.
        assert!(!schedule.take_text_due(t0 + Duration::from_millis(689), normal));
        assert!(schedule.take_text_due(t0 + Duration::from_millis(690), normal));
    }

    #[test]
    fn unicode_text_dispatch_uses_bulk_and_falls_back_to_utf16_units() {
        let mut bulk_seen = String::new();
        let mut fallback_units = Vec::new();
        let mut dummy = ();
        assert!(inject_unicode_with_fallback(
            &mut dummy,
            "안녕🚀",
            |_, text| -> Result<(), &'static str> {
                bulk_seen = text.to_owned();
                Ok(())
            },
            |_, ev| -> Result<(), &'static str> {
                fallback_units.push(ev.key_code);
                Ok(())
            },
        ));
        assert_eq!(bulk_seen, "안녕🚀");
        assert!(fallback_units.is_empty());

        // When bulk returns Err, fallback emits every UTF-16 code unit in order.
        assert!(inject_unicode_with_fallback(
            &mut dummy,
            "한🚀",
            |_, _| -> Result<(), &'static str> { Err("unsupported") },
            |_, ev| -> Result<(), &'static str> {
                assert_eq!(ev.event_type, ferryx_rd_proto::InputEventType::UnicodeChar);
                fallback_units.push(ev.key_code);
                Ok(())
            },
        ));
        assert_eq!(fallback_units, vec![0xD55C, 0xD83D, 0xDE80]);
    }

    #[test]
    fn input_queue_does_not_coalesce_discrete_and_pixel_wheel_events() {
        let mut queue = InputQueue::default();
        let discrete = InputEvent::scroll_wheel(
            0.5,
            0.5,
            0.0,
            120.0,
            ferryx_rd_proto::Modifiers::empty(),
            true,
        );
        let pixel = InputEvent::scroll_wheel(
            0.5,
            0.5,
            0.0,
            10.0,
            ferryx_rd_proto::Modifiers::empty(),
            false,
        );
        queue.pending.push_back(QueuedInput::Event(1, discrete));
        assert!(!queue.coalesce(2, &pixel));
        assert!(queue.coalesce(3, &discrete));
        match queue.pending.back() {
            Some(QueuedInput::Event(seq, ev)) => {
                assert_eq!(*seq, 3);
                assert!(ev.is_discrete_wheel());
                assert_eq!(ev.scroll_dy, 240.0);
            }
            _ => panic!("expected coalesced discrete wheel event"),
        }
    }

    #[test]
    fn bgra_to_nv12_persistent_reuses_buffer_applies_dirty_rects_and_averages_2x2_chroma() {
        let (w, h) = (16u32, 16u32);
        let stride = (w * 4) as usize;
        // Frame 1: solid blue (B=255, G=0, R=0, A=255).
        let mut bgra = vec![0u8; stride * h as usize];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 255;
            px[3] = 255;
        }
        let mut persistent = None;
        let frame1 = bgra_to_nv12_persistent(w, h, &bgra, stride, &[(0, 0, 4, 4)], &mut persistent)
            .expect("cold frame converts full buffer");
        let ptr1 = frame1.as_ptr();
        // Verify full frame was converted even though dirty_rects was small on cold start.
        let y_blue = ((29u32 * 255 + 128) >> 8) as u8;
        assert!(frame1[..(w * h) as usize].iter().all(|&y| y == y_blue));

        // Frame 2: paint red (B=0, G=0, R=255) in an odd-aligned 3x3 patch (3, 3, 3, 3)
        // while keeping frame1 alive to verify copy-on-write isolation.
        for y in 3..6usize {
            for x in 3..6usize {
                let off = y * stride + x * 4;
                bgra[off] = 0;
                bgra[off + 1] = 0;
                bgra[off + 2] = 255;
            }
        }
        let frame2 = bgra_to_nv12_persistent(w, h, &bgra, stride, &[(3, 3, 3, 3)], &mut persistent)
            .expect("dirty rect update with live Arc clones cleanly");
        assert_ne!(frame2.as_ptr(), ptr1);
        // Frame 1 must remain completely untouched.
        assert!(frame1[..(w * h) as usize].iter().all(|&y| y == y_blue));
        let y_red = ((77u32 * 255 + 128) >> 8) as u8;
        assert_eq!(frame2[3 * w as usize + 3], y_red);
        assert_eq!(frame2[0], y_blue);

        // Drop encoder references so Arc strong_count == 1 -> in-place zero-alloc reuse!
        drop(frame1);
        let ptr2 = frame2.as_ptr();
        drop(frame2);
        let frame3 = bgra_to_nv12_persistent(w, h, &bgra, stride, &[(2, 2, 4, 4)], &mut persistent)
            .expect("in-place reuse");
        assert_eq!(frame3.as_ptr(), ptr2);

        // Verify 2x2 vertical chroma averaging: even row pure red, odd row pure blue.
        let mut split_bgra = vec![0u8; 2 * 4 * 2];
        // Row 0: red
        for x in 0..2 {
            split_bgra[x * 4 + 2] = 255;
            split_bgra[x * 4 + 3] = 255;
        }
        // Row 1: blue
        for x in 0..2 {
            split_bgra[8 + x * 4] = 255;
            split_bgra[8 + x * 4 + 3] = 255;
        }
        let mut small_persistent = None;
        let split_nv12 = bgra_to_nv12_persistent(2, 2, &split_bgra, 8, &[], &mut small_persistent)
            .expect("2x2 split chroma");
        // Average of R=255 and B=255 across 2x2 -> r_avg=128, g_avg=0, b_avg=128.
        let expected_u = (128 + ((-43 * 128 + 128 * 128 + 128) >> 8)).clamp(0, 255) as u8;
        let expected_v = (128 + ((128 * 128 - 21 * 128 + 128) >> 8)).clamp(0, 255) as u8;
        assert_eq!(split_nv12[4], expected_u);
        assert_eq!(split_nv12[5], expected_v);

        // Bad-condition inputs: odd dims, short buffer, out-of-bounds/zero dirty rects, resize.
        assert!(bgra_to_nv12_persistent(15, 16, &bgra, stride, &[], &mut persistent).is_err());
        assert!(bgra_to_nv12_persistent(16, 15, &bgra, stride, &[], &mut persistent).is_err());
        assert!(
            bgra_to_nv12_persistent(16, 16, &bgra[..16], stride, &[], &mut persistent).is_err()
        );
        // Out-of-bounds and zero dirty rects must clamp cleanly without panicking.
        assert!(bgra_to_nv12_persistent(
            w,
            h,
            &bgra,
            stride,
            &[(0, 0, 0, 0), (100, 100, 50, 50), (14, 14, 20, 20)],
            &mut persistent
        )
        .is_ok());
        // Resolution change reallocates cleanly.
        let resized = bgra_to_nv12_persistent(
            8,
            8,
            &vec![0u8; 8 * 8 * 4],
            32,
            &[(0, 0, 2, 2)],
            &mut persistent,
        )
        .expect("resize reallocates");
        assert_eq!(resized.len(), 8 * 8 * 3 / 2);
    }

    #[test]
    fn a_dxgi_update_without_rects_is_changed_exactly_when_something_was_presented() {
        // Pointer-only update, and the first one after the duplication (re)opened.
        assert!(dxgi_unchanged(false, 0));
        assert!(!dxgi_unchanged(true, 0));

        // A presented picture is changed, and without rects all of it reaches the encoder.
        assert!(!dxgi_unchanged(false, 1));
        let (w, h) = (16_u32, 16_u32);
        let stride = (w * 4) as usize;
        let mut persistent = None;
        let black = vec![0_u8; stride * h as usize];
        bgra_to_nv12_persistent(w, h, &black, stride, &[], &mut persistent).unwrap();
        let white = vec![255_u8; stride * h as usize];
        let frame = bgra_to_nv12_persistent(w, h, &white, stride, &[], &mut persistent).unwrap();
        assert!(frame[..(w * h) as usize].iter().all(|&y| y == 255));
    }

    #[test]
    fn parse_xrandr_monitors_extracts_connected_displays_and_primary() {
        let sample = "\
Screen 0: minimum 320 x 200, current 4480 x 1440, maximum 16384 x 16384
DP-1 connected primary 2560x1440+0+0 (normal left inverted right x axis y axis) 597mm x 336mm
   2560x1440     59.95*+
HDMI-1 disconnected (normal left inverted right x axis y axis)
DP-2 connected 1920x1080+2560+0 (normal left inverted right x axis y axis) 527mm x 296mm
   1920x1080     60.00*+
";
        let displays = parse_xrandr_monitors(sample);
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[0].name, "DP-1");
        assert_eq!((displays[0].width, displays[0].height), (2560, 1440));
        assert!(displays[0].primary);
        assert_eq!(displays[1].name, "DP-2");
        assert_eq!((displays[1].width, displays[1].height), (1920, 1080));
        assert!(!displays[1].primary);
    }

    #[test]
    fn mac_initial_display_resolution_prefers_live_probe_and_falls_back_cleanly() {
        let stale = DisplayInfo {
            desktop_x: 0,
            desktop_y: 0,
            logical_width: 1440,
            logical_height: 900,
            pixel_width: 2880,
            pixel_height: 1800,
            scale_factor_milli: 2_000,
        };
        let live_main = DisplayInfo {
            desktop_x: 0,
            desktop_y: 0,
            logical_width: 1728,
            logical_height: 1117,
            pixel_width: 3456,
            pixel_height: 2234,
            scale_factor_milli: 2_000,
        };
        let live_secondary = DisplayInfo {
            desktop_x: 1728,
            desktop_y: -120,
            logical_width: 2560,
            logical_height: 1440,
            pixel_width: 5120,
            pixel_height: 2880,
            scale_factor_milli: 2_000,
        };

        // 1. Default config (output_name = None) reads live main display instead of stale bind-time config.
        let resolved = resolve_initial_mac_display(
            None,
            stale,
            |_| panic!("id probe must not run when output_name is None"),
            || Some(live_main),
        );
        assert_eq!(resolved, live_main);

        // 2. Numeric output_name probes that specific display first without calling main probe.
        let resolved = resolve_initial_mac_display(
            Some("42"),
            stale,
            |id| {
                assert_eq!(id, 42);
                Some(live_secondary)
            },
            || panic!("main probe must not run when configured display ID resolves"),
        );
        assert_eq!(resolved, live_secondary);

        // 3. Missing configured display ID falls back to live main display.
        let resolved = resolve_initial_mac_display(Some("42"), stale, |_| None, || Some(live_main));
        assert_eq!(resolved, live_main);

        // 4. Non-numeric output_name falls back to live main display.
        let resolved = resolve_initial_mac_display(
            Some("main"),
            stale,
            |_| panic!("id probe must not run for non-numeric output_name"),
            || Some(live_main),
        );
        assert_eq!(resolved, live_main);

        // 5. When all live probes fail (e.g. headless/asleep), bind-time fallback is preserved.
        let resolved = resolve_initial_mac_display(Some("42"), stale, |_| None, || None);
        assert_eq!(resolved, stale);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_bgra_to_nv12_4k_dirty_vs_full() {
        use std::hint::black_box;
        let (w, h) = (3840u32, 2160u32);
        let stride = (w * 4) as usize;
        let bgra = vec![128u8; stride * h as usize];
        let mut persistent = None;
        // Warm up persistent buffer.
        let _ = bgra_to_nv12_persistent(w, h, &bgra, stride, &[], &mut persistent).unwrap();

        let iters = 15u32;
        let t0 = Instant::now();
        for _ in 0..iters {
            let nv12 =
                bgra_to_nv12_persistent(w, h, black_box(&bgra), stride, &[], &mut persistent)
                    .unwrap();
            black_box(nv12);
        }
        let full_ms = t0.elapsed().as_secs_f64() * 1e3 / f64::from(iters);

        let dirty = [(200u32, 200u32, 960u32, 432u32)]; // ~5% of 4K
        let t1 = Instant::now();
        for _ in 0..iters {
            let nv12 =
                bgra_to_nv12_persistent(w, h, black_box(&bgra), stride, &dirty, &mut persistent)
                    .unwrap();
            black_box(nv12);
        }
        let dirty_ms = t1.elapsed().as_secs_f64() * 1e3 / f64::from(iters);
        println!(
            "10WH_BENCH bgra_to_nv12_4k_full_ms={full_ms:.3} bgra_to_nv12_4k_dirty5pct_ms={dirty_ms:.3}"
        );
    }
}
