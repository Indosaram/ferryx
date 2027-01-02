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

use crate::wire;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
use ferryx_foundation::scoped_contracts::Epoch;
use ferryx_paired_host::direct::datagram::{
    send_datagram_checked, DatagramChannelGuard, DatagramSendOutcome,
};
use ferryx_paired_host::direct_route::GLOBAL_DIRECT_ROUTES;
use ferryx_paired_host_runtime::client::{
    ClientError, MachineClient, RdBridgeTransport, RdStreamConnection, RemoteDesktopRoute,
};
use ferryx_paired_host_runtime::secure_http::PairedSocket;
use ferryx_paired_host_runtime::service::PairedHostService;
use ferryx_rd_app::ipc_stats::RdTelemetry;
use ferryx_remote_rd_gateway::LAST_MESSAGES_WAIT;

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
pub const RD_NO_DISPLAY: &str = "RD_NO_DISPLAY";
pub const RD_DISPLAY_SESSION_UNAVAILABLE: &str = "RD_DISPLAY_SESSION_UNAVAILABLE";
pub const RD_PERMISSION_DENIED: &str = "RD_PERMISSION_DENIED";
pub const RD_SHARE_REFUSED: &str = "RD_SHARE_REFUSED";
pub const RD_SHARE_RELAY_REQUIRED: &str = "RD_SHARE_RELAY_REQUIRED";
pub const RD_SHARE_UNSUPPORTED: &str = "RD_SHARE_UNSUPPORTED";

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
        ("RD_PERMISSION_DENIED", _) => (
            RD_PERMISSION_DENIED,
            "Screen Recording permission is not granted to Ferryx on that machine",
        ),
        ("RD_NO_DISPLAY", _) => (
            RD_NO_DISPLAY,
            "No active display is available on that machine (display asleep or lid closed)",
        ),
        ("RD_DISPLAY_SESSION_UNAVAILABLE", _) => (
            RD_DISPLAY_SESSION_UNAVAILABLE,
            "That machine's Ferryx daemon lost its macOS GUI display session; restart Ferryx on that machine",
        ),
        ("RD_HOST_UNAVAILABLE", _) => (
            RD_HOST_START_FAILED,
            "That machine's remote desktop host could not start",
        ),
        ("RD_SHARE_REFUSED", _) => (
            RD_SHARE_REFUSED,
            "That share has ended or belongs to another device",
        ),
        ("RD_SHARE_RELAY_REQUIRED", _) => (
            RD_SHARE_RELAY_REQUIRED,
            "A share works only through the relay",
        ),
        ("RD_SHARE_UNSUPPORTED", _) => (
            RD_SHARE_UNSUPPORTED,
            "The remote desktop service on that machine cannot host shares",
        ),
        ("RD_HOST_DISABLED", _) | (_, Some(409)) => (
            RD_HOST_DISABLED,
            "Remote desktop hosting is off on that machine",
        ),
        ("NOT_FOUND", _) | ("PAIRED_HOST_CAPABILITY_UNAVAILABLE", _) => (
            RD_UNSUPPORTED,
            "That machine's Ferryx does not offer remote desktop",
        ),
        ("REPAIR_REQUIRED", _) => (
            RD_REPAIR_REQUIRED,
            ferryx_paired_host_runtime::service::ADD_AGAIN_MESSAGE,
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
    /// The joined share the stream uses instead of a Machine grant.
    pub share: Option<String>,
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
            if let Some(payload) = self.try_next() {
                return payload;
            }
            self.added.notified().await;
        }
    }

    /// The oldest fresh datagram already queued, if any, without waiting.
    fn try_next(&self) -> Option<Bytes> {
        let mut waiting = self.waiting.lock();
        while let Some((since, payload)) = waiting.pop_front() {
            if since.elapsed() < DATAGRAM_MAX_WAIT {
                return Some(payload);
            }
        }
        None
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
async fn deliver_datagram(udp: &UdpSocket, udp_peer: &Mutex<Option<SocketAddr>>, payload: &[u8]) {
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
            send_datagram_checked(connection, self.channel_id, payload) == DatagramSendOutcome::Sent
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
    pub _lease: Option<ferryx_ssh::master::MasterLease>,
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
        share: Option<String>,
    },
    Ssh {
        first: SshRdStream,
        host: ferryx_ssh::SshHost,
    },
}

pub fn parse_ssh_bridge_header(line: &str, now_unix_ms: u64) -> Result<PairingRecord, IpcError> {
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
/// Prefer `ferryx.exe` ahead of `ferryx-cli.exe` because the desktop binary always includes
/// `remote-desktop` while standalone `ferryx-cli.exe` builds may omit it.
const WINDOWS_RD_BRIDGE_SCRIPT: &str = concat!(
    "$installed = @(",
    "(Join-Path $env:LOCALAPPDATA 'Ferryx\\ferryx.exe'), ",
    "(Join-Path $env:ProgramFiles 'Ferryx\\ferryx.exe'), ",
    "(Join-Path $env:LOCALAPPDATA 'Ferryx\\ferryx-cli.exe'), ",
    "(Join-Path $env:ProgramFiles 'Ferryx\\ferryx-cli.exe')",
    "); ",
    "$candidates = @(",
    "(Join-Path $env:LOCALAPPDATA 'Microsoft\\WindowsApps\\ferryx.exe'), ",
    "(Join-Path $env:LOCALAPPDATA 'Ferryx\\bin\\ferryx-cli.exe'), ",
    "(Join-Path $env:USERPROFILE '.local\\bin\\ferryx-cli.exe')",
    "); ",
    "$bin = $null; ",
    "foreach ($p in $installed) { if ($p -and (Test-Path -LiteralPath $p)) { $bin = $p; break } }; ",
    "if (-not $bin) { ",
    "  foreach ($name in @('ferryx.exe', 'ferryx', 'ferryx-cli.exe', 'ferryx-cli')) { ",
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

pub fn ssh_rd_bridge_remote_command(
    env: Option<&ferryx_ssh::runtime::RemoteEnvironment>,
) -> String {
    match env {
        Some(env) if env.platform == ferryx_ssh::runtime::RemotePlatform::Windows => {
            env.executor.command(WINDOWS_RD_BRIDGE_SCRIPT)
        }
        _ => POSIX_RD_BRIDGE_CMD.to_owned(),
    }
}

pub fn ssh_rd_bridge_args(
    host: &ferryx_ssh::SshHost,
    master_socket: Option<&std::path::Path>,
    env: Option<&ferryx_ssh::runtime::RemoteEnvironment>,
) -> Vec<String> {
    let mut args = match master_socket {
        Some(socket) => ferryx_ssh::master::client_reuse_args(socket),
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
    host: &ferryx_ssh::SshHost,
    now_unix_ms: u64,
) -> Result<OpenedSshRdBridge, IpcError> {
    use tokio::io::AsyncBufReadExt as _;
    let program = ferryx_ssh::exec::resolve_ssh_program().unwrap_or_else(|_| "ssh".to_owned());
    let env = ferryx_ssh::runtime::detect(host).await.ok();
    let lease = ferryx_ssh::master::acquire(host).await.ok().flatten();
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
            ferryx_ssh::runtime::invalidate(host);
            return Err(rd_error(
                RD_HOST_OFFLINE,
                "SSH host closed before sending remote desktop pairing header",
            ));
        }
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            let _ = child.kill().await;
            ferryx_ssh::runtime::invalidate(host);
            return Err(rd_error(
                RD_CONNECT_FAILED,
                format!("Reading SSH bridge header failed: {error}"),
            ));
        }
        Err(_) => {
            let _ = child.kill().await;
            ferryx_ssh::runtime::invalidate(host);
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
            if matches!(&error.code, IpcErrorCode::Custom(code) if code == RD_CONNECT_FAILED) {
                ferryx_ssh::runtime::invalidate(host);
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
    use ferryx_remote_rd_gateway::{append_stdio_frame, read_stdio_frame, StreamChannel};
    const SSH_STDIO_FLUSH_BATCH_LIMIT: usize = 64;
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
        let mut batch = Vec::with_capacity(64 * 1024);
        loop {
            batch.clear();
            let framed = tokio::select! {
                biased;
                read = tcp_read.read(&mut tcp_buf) => match read {
                    Ok(0) | Err(_) => return,
                    Ok(n) => append_stdio_frame(&mut batch, StreamChannel::Tcp, &tcp_buf[..n]),
                },
                payload = waiting.next() => {
                    append_stdio_frame(&mut batch, StreamChannel::Udp, &payload)
                }
            };
            if framed.is_err() {
                tokio::time::sleep(LAST_MESSAGES_WAIT).await;
                return;
            }
            for _ in 1..SSH_STDIO_FLUSH_BATCH_LIMIT {
                let Some(payload) = waiting.try_next() else {
                    break;
                };
                if append_stdio_frame(&mut batch, StreamChannel::Udp, &payload).is_err() {
                    break;
                }
            }
            if output.write_all(&batch).await.is_err() || output.flush().await.is_err() {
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
    host: ferryx_ssh::SshHost,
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
                        source.share.as_deref(),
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
    use ferryx_paired_host::direct::datagram::{
        decode_datagram_frame, spawn_datagram_reader, DatagramMux, DATAGRAM_CHANNEL_CAPACITY,
    };
    use ferryx_paired_host::direct::{create_quic_endpoint, generate_ephemeral_cert};
    use ferryx_paired_host::direct_route::DirectGuard;
    use ferryx_paired_host_runtime::secure_http::PairedStream;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    fn http_error(code: &str, status: u16) -> ClientError {
        let mut details = serde_json::Map::new();
        details.insert("httpStatus".into(), serde_json::json!(status));
        ClientError {
            code: code.to_owned(),
            machine_error: Some(Box::new(ferryx_remote_core::machine_error::MachineError {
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
        use ferryx_remote_rd_gateway::{read_stdio_frame, write_stdio_frame, StreamChannel};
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
        use ferryx_remote_rd_gateway::{write_stdio_frame, StreamChannel};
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
        use ferryx_remote_rd_gateway::{read_stdio_frame, write_stdio_frame, StreamChannel};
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
        assert_eq!(
            code_of(&map_client_error(&ClientError::local("RD_NO_DISPLAY"))),
            RD_NO_DISPLAY
        );
        assert_eq!(
            code_of(&map_client_error(&ClientError::local(
                "RD_DISPLAY_SESSION_UNAVAILABLE"
            ))),
            RD_DISPLAY_SESSION_UNAVAILABLE
        );
        assert_eq!(
            code_of(&map_client_error(&ClientError::local(
                "RD_PERMISSION_DENIED"
            ))),
            RD_PERMISSION_DENIED
        );
        for code in [
            RD_SHARE_REFUSED,
            RD_SHARE_RELAY_REQUIRED,
            RD_SHARE_UNSUPPORTED,
            RD_HOST_DISABLED,
        ] {
            assert_eq!(code_of(&map_client_error(&ClientError::local(code))), code);
        }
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
        let body = serde_json::json!({ "pairingId": "p1", "keyB64": short, "hostName": "Desk" });
        assert!(pairing_record(body.to_string().as_bytes(), 0).is_err());
        assert!(pairing_record(b"not json", 0).is_err());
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

        let err_line =
            r#"{"error":{"code":"RD_HOST_DISABLED","message":"remote desktop hosting is off"}}"#;
        let err = parse_ssh_bridge_header(err_line, 1234).unwrap_err();
        assert_eq!(code_of(&err), RD_HOST_DISABLED);
    }

    #[test]
    fn ssh_rd_bridge_args_builds_posix_and_windows_commands() {
        use ferryx_ssh::runtime::{RemoteEnvironment, RemoteExecutor, RemotePlatform};
        use ferryx_ssh::{SshAuthMethod, SshHost, SshHostSource};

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
        use ferryx_remote_rd_gateway::{read_stdio_frame, write_stdio_frame, StreamChannel};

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
            let (udp_seen_tx, udp_seen) = tokio::sync::oneshot::channel();
            let stdin_collector = tokio::spawn(async move {
                let mut udp_seen_tx = Some(udp_seen_tx);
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
                                if let Some(seen) = udp_seen_tx.take() {
                                    let _ = seen.send(());
                                }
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
            // The pump drops a host datagram until the client's own has named its address.
            udp_seen.await.expect("client udp reaches ssh stdin");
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
        use ferryx_remote_rd_gateway::{read_stdio_frame, write_stdio_frame, StreamChannel};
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
