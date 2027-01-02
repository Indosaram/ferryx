//! Bad-network benchmark of the paired relay path (plan relay-path-quality, todo 6).
//! `scripts/relay-perf/netem.sh` runs it inside its client network namespace; it starts a real
//! `ferryx-relay` and, as `forward`, a TCP hop in the relay namespace and, as `host`, itself
//! in the host namespace. The client dials the hop as `localhost`, which the script's private
//! mount namespace resolves to the relay's veth address.
//!
//! The host role is the real enrolled-identity `RelayClient` in front of the real gateway router, with
//! three test routes: an `execV1` stream that sends a patterned 8 MiB body, a browser tab stream
//! that echoes or ticks (a build with a separate mux for transfers keeps it off that mux, as it
//! does a terminal), and a media stream on the remote desktop route. The forwarder also answers
//! STUN, so a direct path can form without leaving the namespaces. The client role pairs through the relay and drives
//! the paired-host client. Only library API present at b8360fa86 is used, so the same file
//! measures the base revision and later ones.
//!
//! Flags: `--workload echo|echo+bulk|media|direct|direct-echo|direct-echo+bulk` (default echo),
//! `--fault none|close|blackhole SECS|address-change|relay-restart` (default none), `--runs N`
//! (20), `--secs N` (10), `--out DIR`. `direct` types next to the media stream; `direct-echo` and
//! `direct-echo+bulk` are `echo` and `echo+bulk` on the direct path, and a run of theirs fails if
//! its typing or its download went over the relay. One JSON document per run, then a summary JSON
//! with the verdict; `compare BASE NEW` checks two `echo+bulk` summaries for bulk speed.
//!
//! A fault run holds a typing stream, an output-only stream and a silent stream across the fault
//! (`media` holds its datagram stream) and reports each one's recovery. Recovery counts from the
//! fault, from the path being restored for `blackhole`, and from the host's control link being
//! admitted again for `relay-restart` (that link's own reconnect is `linkReconnectMs`).
//!
//! Exit: 0 pass, 1 fail, 3 not decided, 64 usage.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::ws::{Message as GatewayMessage, WebSocket, WebSocketUpgrade};
use axum::extract::Request;
use axum::http::header::CONTENT_LENGTH;
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use ferryx_lib::account::enroll_client::{enroll_machine_named, DeviceKeyPolicy};
use ferryx_lib::paired_host::client::{MachineClient, PairedExecStream, RdBridgeTransport};
use ferryx_lib::paired_host::direct_route::GLOBAL_DIRECT_ROUTES;
use ferryx_lib::paired_host::direct_trust::{self, DirectTrustStore};
use ferryx_lib::paired_host::inventory::HostView;
use ferryx_lib::paired_host::path_select::AttachPath;
use ferryx_lib::paired_host::relay_mux;
use ferryx_lib::paired_host::secure_http::client_attach_public_key;
use ferryx_lib::paired_host::service::{PairedHostService, RedeemGrantRequest, Secret};
use ferryx_lib::remote::auth::load_or_generate_machine_identity;
use ferryx_lib::remote::exec_api::{
    ExecClientControl, ExecServerControl, ExecStartRequest, EXEC_CAPABILITY, EXEC_CHUNK_MAX_BYTES,
    EXEC_FRAME_STDIN, EXEC_FRAME_STDOUT,
};
use ferryx_lib::remote::relay_client::{set_allow_insecure_relay, RelayClient};
use ferryx_lib::remote::server::{create_remote_router, BROWSER_REMOTE_CAPABILITY};
use ferryx_lib::remote::state::RemoteGatewayState;
use ferryx_lib::terminal::TerminalService;
use ferryx_lib::worktree::WorkspaceRegistry;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;

#[path = "../tests/support/account_grant.rs"]
mod account_grant;

/// Where the client dials: the hop in front of the relay, whose dropped connections are `close`.
const FORWARD_PORT: u16 = 8787;
const RELAY_PORT: u16 = 8788;
/// The ports of the library's STUN servers, whose names netem.sh resolves to the relay.
const STUN_PORTS: [u16; 2] = [19302, 3478];
/// The tab id of the interactive stream.
const TAB: &str = "bench";
/// A keystroke (15 digits and a newline) and an output record (`seq u64 | sent_us u64`).
const RECORD: usize = 16;
const KEYSTROKE_EVERY: Duration = Duration::from_millis(50);
const BULK_BYTES: usize = 8 * 1024 * 1024;
const DATAGRAM: usize = 1200;
/// 10 Mbit/s of [`DATAGRAM`]-byte datagrams.
const DATAGRAMS_PER_SEC: f64 = 10_000_000.0 / 8.0 / DATAGRAM as f64;
/// Longest wait for echoes after the last keystroke; longer than the 25 s resume window.
const DRAIN: Duration = Duration::from_secs(30);
/// The relay client resets its reconnect backoff only for a control session this old
/// (`HEALTHY_SESSION_UPTIME`), so relay restarts are spaced by it: otherwise the host's backoff
/// grows from run to run and the runs do not measure the same thing.
const HEALTHY_LINK: Duration = Duration::from_secs(31);
/// Longest wait for typing and downloads to move to the direct path before the first run: a relay
/// connection is not replaced in its first 30 s.
const DIRECT_SETTLE: Duration = Duration::from_secs(180);
/// Fewer runs than this do not decide a p95 or a bulk comparison.
const MIN_RUNS: u64 = 20;
const EXIT_FAIL: i32 = 1;
const EXIT_UNDECIDED: i32 = 3;
const EXIT_USAGE: i32 = 64;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Pass,
    Fail,
    Undecided,
}

impl Verdict {
    fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Undecided => "not decided",
        }
    }
}

#[tokio::main]
async fn main() {
    ferryx_lib::install_crypto_provider();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("host") => host(&args[1..]).await.map(|()| Verdict::Pass),
        Some("forward") => forward(&args[1..]).await.map(|()| Verdict::Pass),
        Some("compare") => match &args[1..] {
            [base, new] => Ok(compare(Path::new(base), Path::new(new))),
            _ => usage("compare needs a base and a new summary JSON"),
        },
        _ => match Plan::parse(&args) {
            Ok(plan) => bench(plan).await,
            Err(error) => usage(&error),
        },
    };
    match outcome {
        Ok(Verdict::Pass) => {}
        Ok(Verdict::Fail) => std::process::exit(EXIT_FAIL),
        Ok(Verdict::Undecided) => std::process::exit(EXIT_UNDECIDED),
        Err(error) => {
            eprintln!("relay_path_quality: {error}");
            std::process::exit(EXIT_FAIL);
        }
    }
}

fn usage(error: &str) -> ! {
    eprintln!("relay_path_quality: {error}");
    std::process::exit(EXIT_USAGE);
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

fn pattern(offset: usize) -> u8 {
    (offset % 251) as u8
}

fn env(name: &str) -> Result<String, String> {
    std::env::var(name)
        .map_err(|_| format!("{name} is not set; run this through scripts/relay-perf/netem.sh"))
}

fn in_netns(pid: &str, program: &Path) -> Command {
    let mut command = Command::new("nsenter");
    command.args(["-t", pid, "-n", "--"]).arg(program);
    command.kill_on_drop(true);
    command
}

fn private_dir(path: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))
}

// ---------------------------------------------------------------- host role

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == name)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

async fn host(args: &[String]) -> Result<(), String> {
    set_allow_insecure_relay(true);
    let relay = flag(args, "--relay").ok_or("host needs --relay")?;
    let account_origin = flag(args, "--account-origin").ok_or("host needs --account-origin")?;
    let enroll_code = flag(args, "--enroll-code").ok_or("host needs --enroll-code")?;
    let dir = ferryx_foundation::remote_paths::canonical_remote_dir()
        .ok_or("cannot resolve the host data directory")?;
    private_dir(&dir)?;
    let enrolled = enroll_machine_named(
        account_origin,
        enroll_code,
        Some("netem-host"),
        DeviceKeyPolicy::Omit,
    )
    .await
    .map_err(|error| format!("host enrollment failed: {error}"))?;
    let identity = load_or_generate_machine_identity(&dir)?;
    if let (Some(peer), Some(key)) = (
        flag(args, "--client-machine-id"),
        flag(args, "--client-public-key"),
    ) {
        direct_trust::provision(DirectTrustStore::at(&dir), peer.into(), key.into(), false)
            .await
            .map_err(|error| format!("cannot pin the client key: {error:?}"))?;
    }
    let state = Arc::new(RemoteGatewayState::new_with_paths(
        Arc::new(TerminalService::default()),
        WorkspaceRegistry::new(),
        Some(dir.join("remote-config.json")),
        Some(dir.join("remote-auth.json")),
    ));
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|error| format!("cannot bind the gateway: {error}"))?;
    let gateway = listener
        .local_addr()
        .map_err(|error| format!("gateway address: {error}"))?;
    // The direct bridge forwards QUIC streams to this address.
    *state.bound_address.write() = Some(gateway.to_string());
    let real = create_remote_router(Arc::clone(&state)).layer(middleware::from_fn(advertise_exec));
    let router = Router::new()
        .route("/api/v1/exec/stream", get(exec_route))
        .route(&format!("/api/v1/browser/{TAB}"), get(exec_route))
        .route("/api/v1/remote-desktop/stream", get(media_route))
        .fallback_service(real);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });

    let client = RelayClient::with_identity(relay, identity.clone(), gateway.to_string())
        .with_auth_manager((*state.auth_manager).clone());
    let runner = client.clone();
    let tunnel = tokio::spawn(async move { runner.run().await });
    let mut poll = tokio::time::interval(Duration::from_millis(20));
    tokio::time::timeout(Duration::from_secs(30), async {
        while !client.control_channel_accepted() {
            poll.tick().await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "{relay} did not accept the control channel: {:?}",
            client.last_control_close_reason()
        )
    })?;
    println!(
        "{}",
        json!({
            "event": "ready",
            "atUs": now_us(),
            "machineId": identity.machine_id,
            "publicKey": identity.public_key,
            "machineRecordId": enrolled.machine_record_id,
            "enrollmentEpoch": enrolled.enrollment_epoch,
        })
    );
    // Report every control link change; the bench times relay restarts from readmission.
    let mut up = true;
    loop {
        if server.is_finished() || tunnel.is_finished() {
            return Err("the gateway or the relay client stopped".into());
        }
        poll.tick().await;
        let accepted = client.control_channel_accepted();
        if accepted != up {
            up = accepted;
            println!("{}", json!({"event": "link", "up": up, "atUs": now_us()}));
        }
    }
}

/// The real capability document plus those of the test routes: the library offers no public way to
/// give the real gateway the machine services its own routes need.
async fn advertise_exec(request: Request, next: Next) -> Response {
    let capabilities = request.uri().path() == "/api/v1/capabilities";
    let response = next.run(request).await;
    if !capabilities || !response.status().is_success() {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let document = match axum::body::to_bytes(body, 1 << 20).await {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let mut document = match document {
        Ok(document) => document,
        Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    };
    let Some(list) = document["capabilities"].as_array_mut() else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "no capability list").into_response();
    };
    list.extend([json!(EXEC_CAPABILITY), json!(BROWSER_REMOTE_CAPABILITY)]);
    parts.headers.remove(CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(document.to_string()))
}

async fn exec_route(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(serve_exec)
}

/// `echo` returns stdin as stdout until stdin ends; `bulk` sends [`BULK_BYTES`] of pattern;
/// `tick` sends timed records until stdin ends, then one with `sent_us` 0 carrying the total.
async fn serve_exec(mut socket: WebSocket) {
    let Some(Ok(GatewayMessage::Text(start))) = socket.recv().await else {
        eprintln!("exec route: no start frame");
        return;
    };
    let command = match serde_json::from_str::<ExecStartRequest>(start.as_str()) {
        Ok(start) => start.command,
        Err(error) => {
            eprintln!("exec route: malformed start frame: {error}");
            return;
        }
    };
    match command.as_str() {
        "echo" => loop {
            match socket.recv().await {
                Some(Ok(GatewayMessage::Binary(data)))
                    if data.first() == Some(&EXEC_FRAME_STDIN) =>
                {
                    let mut out = data.to_vec();
                    out[0] = EXEC_FRAME_STDOUT;
                    if socket
                        .send(GatewayMessage::Binary(out.into()))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Some(Ok(GatewayMessage::Text(_))) => break,
                Some(Ok(GatewayMessage::Close(_))) | Some(Err(_)) | None => return,
                Some(Ok(_)) => {}
            }
        },
        "tick" => {
            let mut tick = tokio::time::interval(KEYSTROKE_EVERY);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut seq = 0u64;
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if send_record(&mut socket, seq, now_us()).await.is_err() {
                            return;
                        }
                        seq += 1;
                    }
                    message = socket.recv() => match message {
                        Some(Ok(GatewayMessage::Text(_))) => break,
                        Some(Ok(GatewayMessage::Close(_))) | Some(Err(_)) | None => return,
                        Some(Ok(_)) => {}
                    },
                }
            }
            if send_record(&mut socket, seq, 0).await.is_err() {
                return;
            }
        }
        "bulk" => {
            for start in (0..BULK_BYTES).step_by(EXEC_CHUNK_MAX_BYTES) {
                let end = (start + EXEC_CHUNK_MAX_BYTES).min(BULK_BYTES);
                let mut out = vec![EXEC_FRAME_STDOUT];
                out.extend((start..end).map(pattern));
                if socket
                    .send(GatewayMessage::Binary(out.into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        other => {
            eprintln!("exec route: unknown command {other:?}");
            return;
        }
    }
    let exit = ExecServerControl::Exit {
        exit_code: Some(0),
        signal: None,
    };
    let sent = match serde_json::to_string(&exit) {
        Ok(text) => socket.send(GatewayMessage::Text(text.into())).await,
        Err(error) => return eprintln!("exec route: cannot encode exit: {error}"),
    };
    if let Err(error) = sent {
        eprintln!("exec route: cannot send exit: {error}");
    }
}

async fn send_record(socket: &mut WebSocket, seq: u64, sent_us: u64) -> Result<(), axum::Error> {
    let mut out = vec![EXEC_FRAME_STDOUT];
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&sent_us.to_be_bytes());
    socket.send(GatewayMessage::Binary(out.into())).await
}

async fn media_route(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(serve_media)
}

/// Paced datagrams of `seq u64 | sent_us u64 | zeros` until the viewer goes away.
async fn serve_media(mut socket: WebSocket) {
    let started = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(5));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut seq = 0u64;
    loop {
        tick.tick().await;
        let due = (started.elapsed().as_secs_f64() * DATAGRAMS_PER_SEC) as u64;
        while seq < due {
            let mut datagram = vec![0u8; DATAGRAM];
            datagram[..8].copy_from_slice(&seq.to_be_bytes());
            datagram[8..16].copy_from_slice(&now_us().to_be_bytes());
            if socket
                .send(GatewayMessage::Binary(datagram.into()))
                .await
                .is_err()
            {
                return;
            }
            seq += 1;
        }
    }
}

// ---------------------------------------------------------------- bench role

#[derive(Clone, Copy, PartialEq, Eq)]
enum Workload {
    Echo,
    EchoBulk,
    Media,
    /// Typing next to the media stream, on the direct path.
    Direct,
    DirectEcho,
    DirectEchoBulk,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::EchoBulk => "echo+bulk",
            Self::Media => "media",
            Self::Direct => "direct",
            Self::DirectEcho => "direct-echo",
            Self::DirectEchoBulk => "direct-echo+bulk",
        }
    }

    fn is_direct(self) -> bool {
        matches!(self, Self::Direct | Self::DirectEcho | Self::DirectEchoBulk)
    }

    fn has_media(self) -> bool {
        matches!(self, Self::Media | Self::Direct)
    }

    fn has_bulk(self) -> bool {
        matches!(self, Self::EchoBulk | Self::DirectEchoBulk)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    Close,
    Blackhole(u64),
    AddressChange,
    RelayRestart,
}

impl Fault {
    /// The plan's bound on the p95 recovery time.
    fn recovery_limit_ms(self) -> Option<f64> {
        match self {
            Self::None => None,
            Self::Close | Self::RelayRestart => Some(2000.0),
            Self::AddressChange => Some(5000.0),
            Self::Blackhole(_) => Some(8000.0),
        }
    }

    fn name(self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Close => "close".into(),
            Self::Blackhole(secs) => format!("blackhole{secs}"),
            Self::AddressChange => "address-change".into(),
            Self::RelayRestart => "relay-restart".into(),
        }
    }
}

struct Plan {
    workload: Workload,
    fault: Fault,
    runs: usize,
    secs: u64,
    out: PathBuf,
}

impl Plan {
    /// The streams whose recovery a fault run measures; none without a fault.
    fn channels(&self) -> &'static [&'static str] {
        match (self.fault, self.workload) {
            (Fault::None, _) => &[],
            (_, Workload::Media) => &["media"],
            (_, Workload::Direct) => &["typing", "output", "idle", "media"],
            (
                _,
                Workload::Echo
                | Workload::EchoBulk
                | Workload::DirectEcho
                | Workload::DirectEchoBulk,
            ) => &["typing", "output", "idle"],
        }
    }

    fn parse(args: &[String]) -> Result<Self, String> {
        let mut plan = Self {
            workload: Workload::Echo,
            fault: Fault::None,
            runs: 20,
            secs: 10,
            out: PathBuf::from("relay-path-quality-results"),
        };
        let mut args = args.iter();
        while let Some(name) = args.next() {
            let mut value = || {
                args.next()
                    .ok_or_else(|| format!("{name} requires a value"))
            };
            let number = |text: &str| {
                text.parse::<u64>()
                    .ok()
                    .filter(|number| *number > 0)
                    .ok_or_else(|| format!("{name}: {text:?} is not a positive number"))
            };
            match name.as_str() {
                "--workload" => {
                    plan.workload = match value()?.as_str() {
                        "echo" => Workload::Echo,
                        "echo+bulk" => Workload::EchoBulk,
                        "media" => Workload::Media,
                        "direct" => Workload::Direct,
                        "direct-echo" => Workload::DirectEcho,
                        "direct-echo+bulk" => Workload::DirectEchoBulk,
                        other => return Err(format!("unknown workload {other:?}")),
                    }
                }
                "--fault" => {
                    plan.fault = match value()?.as_str() {
                        "none" => Fault::None,
                        "close" => Fault::Close,
                        "blackhole" => Fault::Blackhole(number(value()?)?),
                        "address-change" => Fault::AddressChange,
                        "relay-restart" => Fault::RelayRestart,
                        other => return Err(format!("unknown fault {other:?}")),
                    }
                }
                "--runs" => plan.runs = number(value()?)? as usize,
                "--secs" => plan.secs = number(value()?)?,
                "--out" => plan.out = PathBuf::from(value()?),
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(plan)
    }

    /// The fault lands halfway; the run then lasts long enough to see the recovery.
    fn timing(&self) -> (Duration, Duration) {
        let fault_at = self.secs / 2;
        let end = match self.fault {
            Fault::Blackhole(secs) => self.secs.max(fault_at + secs + 10),
            Fault::None => self.secs,
            _ => self.secs.max(fault_at + 10),
        };
        (Duration::from_secs(fault_at), Duration::from_secs(end))
    }
}

fn accept_ip(listen: &str) -> Result<std::net::IpAddr, String> {
    listen
        .parse::<SocketAddr>()
        .map(|address| address.ip())
        .map_err(|error| format!("--listen {listen}: {error}"))
}

/// Answers each STUN binding request with the IPv4 address it came from.
async fn serve_stun(socket: UdpSocket) {
    let mut request = [0u8; 512];
    loop {
        let (length, from) = match socket.recv_from(&mut request).await {
            Ok(received) => received,
            Err(error) => return eprintln!("STUN: {error}"),
        };
        let SocketAddr::V4(mapped) = from else {
            continue;
        };
        if length < 20 {
            continue;
        }
        let cookie = 0x2112_a442_u32;
        let mut response = vec![0x01, 0x01, 0, 12];
        response.extend_from_slice(&request[4..20]);
        response.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
        response.extend_from_slice(&(mapped.port() ^ (cookie >> 16) as u16).to_be_bytes());
        response.extend_from_slice(&(u32::from(*mapped.ip()) ^ cookie).to_be_bytes());
        if let Err(error) = socket.send_to(&response, from).await {
            eprintln!("STUN: {error}");
        }
    }
}

/// Pipes one connection both ways and adds what the relay sends to `relayed`.
async fn pipe(
    client: &mut TcpStream,
    relay: &mut TcpStream,
    relayed: &AtomicU64,
) -> std::io::Result<()> {
    let (mut from_client, mut to_client) = client.split();
    let (mut from_relay, mut to_relay) = relay.split();
    let up = async {
        tokio::io::copy(&mut from_client, &mut to_relay).await?;
        to_relay.shutdown().await
    };
    let down = async {
        let mut buffer = vec![0u8; 8192];
        loop {
            let length = from_relay.read(&mut buffer).await?;
            if length == 0 {
                return to_client.shutdown().await;
            }
            relayed.fetch_add(length as u64, Ordering::Relaxed);
            to_client.write_all(&buffer[..length]).await?;
        }
    };
    tokio::try_join!(up, down).map(|_| ())
}

/// The `forward` role: pipes `--listen` to `--to`. A `cut` line on stdin drops every connection
/// open at that moment; a `bytes` line prints how many bytes the relay has sent the client.
async fn forward(args: &[String]) -> Result<(), String> {
    let listen = flag(args, "--listen").ok_or("forward needs --listen")?;
    let upstream = flag(args, "--to").ok_or("forward needs --to")?.to_owned();
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|error| format!("cannot bind {listen}: {error}"))?;
    let (cut, cuts) = watch::channel(0u64);
    let relayed = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&relayed);
    let accept = tokio::spawn(async move {
        loop {
            let mut inbound = match listener.accept().await {
                Ok((inbound, _)) => inbound,
                Err(error) => return eprintln!("forwarder: accept failed: {error}"),
            };
            let mut cuts = cuts.clone();
            cuts.mark_unchanged();
            let upstream = upstream.clone();
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let piped = async {
                    let mut outbound = TcpStream::connect(&upstream).await?;
                    inbound.set_nodelay(true)?;
                    outbound.set_nodelay(true)?;
                    pipe(&mut inbound, &mut outbound, &counter).await
                };
                tokio::select! {
                    result = piped => if let Err(error) = result {
                        eprintln!("forwarder: connection ended: {error}");
                    },
                    _ = cuts.changed() => {}
                }
            });
        }
    });
    let ip = accept_ip(listen)?;
    for port in STUN_PORTS {
        let socket = UdpSocket::bind((ip, port))
            .await
            .map_err(|error| format!("cannot bind STUN port {port}: {error}"))?;
        tokio::spawn(serve_stun(socket));
    }
    println!("ready");
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|error| format!("forwarder stdin: {error}"))?
    {
        match line.as_str() {
            "cut" => cut.send_modify(|cuts| *cuts += 1),
            "bytes" => println!("{}", relayed.load(Ordering::Relaxed)),
            other => return Err(format!("unknown forwarder command {other:?}")),
        }
    }
    accept.abort();
    Ok(())
}

struct Bench {
    client: MachineClient,
    service: PairedHostService,
    host: HostView,
    forwarder: ChildStdin,
    forwarder_replies: Lines<BufReader<ChildStdout>>,
    relay: Child,
    relay_command: RelayCommand,
    host_events: mpsc::UnboundedReceiver<Value>,
    link_up_since_us: u64,
    /// Kept so the host and forwarder processes live as long as the bench.
    _host_process: Child,
    _forwarder_process: Child,
}

struct RelayCommand {
    netns: String,
    program: PathBuf,
    token: String,
    home: PathBuf,
    log: PathBuf,
}

impl RelayCommand {
    fn spawn(&self) -> Result<Child, String> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .map_err(|error| format!("cannot open the relay log: {error}"))?;
        let stderr = log
            .try_clone()
            .map_err(|error| format!("cannot open the relay log: {error}"))?;
        in_netns(&self.netns, &self.program)
            .args(["--port", &RELAY_PORT.to_string()])
            .args(["--machine-token", &self.token])
            .env("FERRYX_DEPLOYMENT_MODE", "selfhost")
            .env(
                "FERRYX_ACCOUNT_ORIGIN",
                format!("http://localhost:{RELAY_PORT}"),
            )
            .env(
                "FERRYX_ACCOUNT_RELAY_ORIGIN",
                format!("http://127.0.0.1:{RELAY_PORT}"),
            )
            .env("HOME", &self.home)
            .env_remove("FERRYX_DATA_DIR")
            .env_remove("FERRYX_ACCOUNT_DATA_DIR")
            .env_remove("FERRYX_RELAY_DATA_DIR")
            .env_remove("FERRYX_RELAY_MACHINE_TOKENS")
            .env_remove("FERRYX_RELAY_PORT")
            .env_remove("RESEND_API_KEY")
            .env_remove("FERRYX_MAIL_WEBHOOK_URL")
            .env_remove("FERRYX_MAIL_WEBHOOK_TOKEN")
            .stdout(log)
            .stderr(stderr)
            .spawn()
            .map_err(|error| format!("cannot start ferryx-relay: {error}"))
    }
}

async fn setup(plan: &Plan) -> Result<Bench, String> {
    set_allow_insecure_relay(true);
    let work = PathBuf::from(env("RPQ_WORK")?);
    for dir in ["relay", "host", "client/paired"] {
        private_dir(&work.join(dir))?;
    }
    let relay_command = RelayCommand {
        netns: env("RPQ_RELAY_PID")?,
        program: PathBuf::from(env("RPQ_RELAY_BIN")?),
        token: uuid::Uuid::new_v4().to_string(),
        home: work.join("relay"),
        log: plan.out.join("relay.log"),
    };
    let relay = relay_command.spawn()?;

    let exe = std::env::current_exe().map_err(|error| format!("current executable: {error}"))?;
    let relay_ip = env("RPQ_RELAY_IP")?;
    let mut forwarder_process = in_netns(&relay_command.netns, &exe)
        .arg("forward")
        .args(["--listen", &format!("{relay_ip}:{FORWARD_PORT}")])
        .args(["--to", &format!("127.0.0.1:{RELAY_PORT}")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start the forwarder: {error}"))?;
    let forwarder = forwarder_process
        .stdin
        .take()
        .ok_or("the forwarder has no stdin")?;
    let forwarder_stdout = forwarder_process
        .stdout
        .take()
        .ok_or("the forwarder has no stdout")?;
    let mut forwarder_replies = BufReader::new(forwarder_stdout).lines();
    match tokio::time::timeout(Duration::from_secs(30), forwarder_replies.next_line()).await {
        Ok(Ok(Some(line))) if line == "ready" => {}
        other => return Err(format!("the forwarder was not ready: {other:?}")),
    }
    // A client dialing anything else would keep a loopback source address through `ip addr`.
    let resolved: Vec<SocketAddr> = tokio::net::lookup_host(("localhost", FORWARD_PORT))
        .await
        .map_err(|error| format!("cannot resolve localhost: {error}"))?
        .collect();
    if resolved.is_empty()
        || resolved
            .iter()
            .any(|addr| addr.ip().to_string() != relay_ip)
    {
        return Err(format!(
            "localhost resolves to {resolved:?}, not to {relay_ip}; run this through netem.sh"
        ));
    }

    let forward_origin = format!("http://localhost:{FORWARD_PORT}");
    let http = reqwest::Client::new();
    account_grant::wait_until_ready(&http, &forward_origin, Duration::from_secs(30)).await?;
    let mail_dir = work.join("relay/.ferryx/account-data/mail");
    let session_token =
        account_grant::sign_in(&http, &forward_origin, &mail_dir, "bench@ferryx.test").await?;
    let enroll_code =
        account_grant::issue_enrollment_code(&http, &forward_origin, &session_token).await?;

    let mut command = in_netns(&env("RPQ_HOST_PID")?, &exe);
    command
        .arg("host")
        .args([
            "--relay",
            &format!("http://{}:{RELAY_PORT}", env("RPQ_HOST_RELAY_IP")?),
        ])
        .args([
            "--account-origin",
            &format!("http://localhost:{RELAY_PORT}"),
        ])
        .args(["--enroll-code", &enroll_code])
        .env("HOME", work.join("host"))
        .env("FERRYX_DATA_DIR", work.join("host/data"))
        .stdout(Stdio::piped())
        .stderr(
            std::fs::File::create(plan.out.join("host.log"))
                .map_err(|error| format!("cannot create the host log: {error}"))?,
        );
    let dir = ferryx_foundation::remote_paths::canonical_remote_dir()
        .ok_or("cannot resolve the client data directory")?;
    private_dir(&dir)?;
    let direct = plan.workload.is_direct();
    if direct {
        let identity = load_or_generate_machine_identity(&dir)?;
        command
            .args(["--client-machine-id", &identity.machine_id])
            .args(["--client-public-key", &identity.public_key]);
    }
    let mut host_process = command
        .spawn()
        .map_err(|error| format!("cannot start the host: {error}"))?;
    let stdout = host_process.stdout.take().ok_or("the host has no stdout")?;
    let (events, mut host_events) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                    Ok(event) => {
                        if events.send(event).is_err() {
                            return;
                        }
                    }
                    Err(error) => eprintln!("unreadable host line: {error}"),
                },
                Ok(None) => return,
                Err(error) => return eprintln!("host stdout: {error}"),
            }
        }
    });
    let ready = tokio::time::timeout(Duration::from_secs(60), host_events.recv())
        .await
        .map_err(|_| "the host was not ready within 60s (see host.log)")?
        .ok_or("the host exited before it was ready (see host.log)")?;
    let text = |key: &str| {
        ready[key]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("the host's ready line has no {key}"))
    };

    let attach_public_key = client_attach_public_key()
        .map_err(|error| format!("cannot load client attach key: {error:?}"))?;
    let grant = account_grant::issue_machine_grant(
        &http,
        &forward_origin,
        &session_token,
        &text("machineRecordId")?,
        &text("enrollmentEpoch")?,
        "netem-host",
        &format!("netem-{}", uuid::Uuid::new_v4()),
        &attach_public_key,
        Duration::from_secs(30),
    )
    .await?;
    let service = PairedHostService::open(work.join("client/paired"));
    let host = service
        .redeem_grant(RedeemGrantRequest {
            relay_origin: forward_origin,
            machine_id: text("machineId")?,
            display_label: "netem-host".into(),
            pairing_token: Secret(grant.pairing_token),
            account_session_token: Secret(session_token),
            machine_attach_public_key: grant.machine_attach_public_key,
            enrollment_epoch: grant.enrollment_epoch,
        })
        .await
        .map_err(|error| format!("pairing failed: {error:?}"))?;
    let client = MachineClient::new();
    if direct {
        direct_trust::provision(
            DirectTrustStore::at(&dir),
            text("machineId")?,
            text("publicKey")?,
            false,
        )
        .await
        .map_err(|error| format!("cannot pin the host key: {error:?}"))?;
        establish_direct(&client, &service, &host).await?;
    }
    let mut bench = Bench {
        client,
        service,
        host,
        forwarder,
        forwarder_replies,
        relay,
        relay_command,
        host_events,
        link_up_since_us: ready["atUs"].as_u64().unwrap_or_else(now_us),
        _host_process: host_process,
        _forwarder_process: forwarder_process,
    };
    if direct && !plan.workload.has_media() {
        tokio::time::timeout(
            DIRECT_SETTLE,
            settle_on_direct(&mut bench, plan.workload.has_bulk()),
        )
        .await
        .map_err(|_| {
            format!(
                "typing or downloads were still on the relay after {}s",
                DIRECT_SETTLE.as_secs()
            )
        })??;
    }
    Ok(bench)
}

/// Bytes the relay has sent the client so far. The host reaches the relay without the forwarder
/// and a direct path is UDP, so nothing else is counted.
async fn relayed_bytes(
    forwarder: &mut ChildStdin,
    replies: &mut Lines<BufReader<ChildStdout>>,
) -> Result<u64, String> {
    forwarder
        .write_all(b"bytes\n")
        .await
        .map_err(|error| format!("cannot ask the forwarder for its byte count: {error}"))?;
    match tokio::time::timeout(Duration::from_secs(5), replies.next_line()).await {
        Ok(Ok(Some(line))) => line
            .parse()
            .map_err(|error| format!("unreadable forwarder byte count {line:?}: {error}")),
        other => Err(format!("no byte count from the forwarder: {other:?}")),
    }
}

/// Opens the streams a direct run uses until they start on the direct path. A connection dialed
/// over the relay is replaced only by a later open.
async fn settle_on_direct(bench: &mut Bench, bulk: bool) -> Result<(), String> {
    let mut retry = tokio::time::interval(Duration::from_secs(1));
    retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        retry.tick().await;
        let before = relayed_bytes(&mut bench.forwarder, &mut bench.forwarder_replies).await?;
        open_exec(&bench.client, &bench.service, &bench.host, "echo").await?;
        if bulk {
            let mut exec = open_exec(&bench.client, &bench.service, &bench.host, "bulk").await?;
            match exec.socket.next().await {
                Some(Ok(_)) => {}
                other => return Err(format!("the first download failed: {other:?}")),
            }
        }
        let relayed = relayed_bytes(&mut bench.forwarder, &mut bench.forwarder_replies)
            .await?
            .saturating_sub(before);
        if typing_is_direct(&bench.host) && (!bulk || relayed < EXEC_CHUNK_MAX_BYTES as u64) {
            return Ok(());
        }
    }
}

/// Whether the connection that carries typing is on the direct path now.
fn typing_is_direct(host: &HostView) -> bool {
    relay_mux::active_path(&host.host_id) == Some(AttachPath::Direct)
}

/// Waits until a remote desktop stream opens over the direct path.
async fn establish_direct(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
) -> Result<(), String> {
    let mut events = GLOBAL_DIRECT_ROUTES.subscribe();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        GLOBAL_DIRECT_ROUTES.clear_backoff_all();
        let connection = client
            .remote_desktop_stream_with_transport(
                service,
                host.host_id.clone(),
                host.generation,
                None,
            )
            .await
            .map_err(|error| format!("cannot open the media stream: {error:?}"))?;
        if matches!(connection.transport, RdBridgeTransport::Direct { .. }) {
            return Ok(());
        }
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Err(_) => return Err("no direct path within 60s".into()),
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err("the direct route channel closed".into())
            }
            Ok(_) => {}
        }
    }
}

fn write_json(path: &Path, document: &Value) -> Result<(), String> {
    let partial = path.with_extension("partial");
    std::fs::write(&partial, format!("{document:#}\n"))
        .and_then(|()| std::fs::rename(&partial, path))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

async fn bench(plan: Plan) -> Result<Verdict, String> {
    let loss: u64 = env("RPQ_LOSS")?
        .parse()
        .map_err(|_| "RPQ_LOSS is not a number")?;
    let revision = env("RPQ_REVISION")?;
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map_err(|error| format!("cannot read the kernel release: {error}"))?;
    std::fs::create_dir_all(&plan.out)
        .map_err(|error| format!("cannot create {}: {error}", plan.out.display()))?;
    let prefix = format!("{}-loss{loss}-{}", plan.workload.name(), plan.fault.name());
    // An interrupted invocation must not leave an earlier one's verdict behind.
    let summary_path = plan.out.join(format!("{prefix}-summary.json"));
    match std::fs::remove_file(&summary_path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("cannot remove {}: {error}", summary_path.display()))
        }
        _ => {}
    }
    let mut bench = setup(&plan).await?;
    let mut documents = Vec::new();
    for run in 1..=plan.runs {
        let mut document = run_once(&mut bench, &plan, loss).await;
        document["workload"] = json!(plan.workload.name());
        document["fault"] = json!(plan.fault.name());
        document["lossPct"] = json!(loss);
        document["run"] = json!(run);
        document["revision"] = json!(revision);
        document["kernel"] = json!(kernel.trim());
        write_json(
            &plan.out.join(format!("{prefix}-run{run:02}.json")),
            &document,
        )?;
        println!("{document}");
        documents.push(document);
    }
    let (mut summary, verdict) = summarize(&plan, &documents);
    summary["workload"] = json!(plan.workload.name());
    summary["fault"] = json!(plan.fault.name());
    summary["lossPct"] = json!(loss);
    summary["revision"] = json!(revision);
    summary["kernel"] = json!(kernel.trim());
    write_json(&summary_path, &summary)?;
    println!("{summary}");
    Ok(verdict)
}

/// Nearest-rank percentile of an ascending slice.
fn percentile(sorted: &[f64], quantile: f64) -> Option<f64> {
    let rank = (quantile * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.saturating_sub(1)).copied()
}

fn summarize(plan: &Plan, documents: &[Value]) -> (Value, Verdict) {
    let failed = documents
        .iter()
        .filter(|document| document["ok"] != true)
        .count();
    let mut verdict = if failed > 0 {
        Verdict::Fail
    } else {
        Verdict::Pass
    };
    let mut recovery = serde_json::Map::new();
    if let Some(limit) = plan.fault.recovery_limit_ms() {
        for channel in plan.channels() {
            let mut values: Vec<f64> = documents
                .iter()
                .filter_map(|document| document["recovery"][*channel].as_f64())
                .collect();
            values.sort_by(f64::total_cmp);
            let p95 = percentile(&values, 0.95);
            let channel_verdict = if (plan.runs as u64) < MIN_RUNS {
                Verdict::Undecided
            } else if values.len() < plan.runs || p95.is_none_or(|p95| p95 > limit) {
                Verdict::Fail
            } else {
                Verdict::Pass
            };
            verdict = match (verdict, channel_verdict) {
                (Verdict::Fail, _) | (_, Verdict::Fail) => Verdict::Fail,
                (Verdict::Undecided, _) | (_, Verdict::Undecided) => Verdict::Undecided,
                (Verdict::Pass, Verdict::Pass) => Verdict::Pass,
            };
            recovery.insert(
                (*channel).to_owned(),
                json!({
                    "n": values.len(),
                    "p95Ms": p95,
                    "limitMs": limit,
                    "verdict": channel_verdict.name(),
                }),
            );
        }
    }
    let (mut bytes, mut busy_secs) = (0u64, 0f64);
    for document in documents {
        bytes += document["bulk"]["bytes"].as_u64().unwrap_or(0);
        busy_secs += document["bulk"]["busySecs"].as_f64().unwrap_or(0.0);
    }
    let mib = bytes as f64 / (1024.0 * 1024.0);
    let summary = json!({
        "summary": true,
        "runsRequested": plan.runs,
        "runsCompleted": documents.len(),
        "runsFailed": failed,
        "recovery": recovery,
        "bulkMibPerSec": (bytes > 0).then(|| mib / busy_secs),
        "verdict": verdict.name(),
    });
    (summary, verdict)
}

/// The bulk speed and revision of a complete `echo+bulk` summary without loss or fault.
fn bulk_speed(path: &Path) -> Result<(f64, String), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let summary: Value = serde_json::from_str(&text)
        .map_err(|error| format!("{} is partial or not JSON: {error}", path.display()))?;
    let runs = summary["runsRequested"].as_u64().unwrap_or(0);
    let complete = summary["summary"] == true
        && runs >= MIN_RUNS
        && summary["runsCompleted"].as_u64() == Some(runs)
        && summary["runsFailed"] == 0
        && summary["workload"] == "echo+bulk"
        && summary["fault"] == "none"
        && summary["lossPct"] == 0;
    match (
        summary["bulkMibPerSec"].as_f64(),
        summary["revision"].as_str(),
    ) {
        (Some(speed), Some(revision)) if complete && speed > 0.0 => {
            Ok((speed, revision.to_owned()))
        }
        _ => Err(format!(
            "{} is not a complete echo+bulk summary of {MIN_RUNS} passing runs at 0% loss",
            path.display()
        )),
    }
}

/// A resumable build's bulk download must reach 0.9 times the base revision's speed.
fn compare(base: &Path, new: &Path) -> Verdict {
    let (verdict, mut report) = match (bulk_speed(base), bulk_speed(new)) {
        (Ok((base_speed, base_revision)), Ok((new_speed, new_revision))) => {
            let ratio = new_speed / base_speed;
            let verdict = if ratio >= 0.9 {
                Verdict::Pass
            } else {
                Verdict::Fail
            };
            let report = json!({
                "baseRevision": base_revision,
                "newRevision": new_revision,
                "baseMibPerSec": base_speed,
                "newMibPerSec": new_speed,
                "ratio": ratio,
                "required": 0.9,
            });
            (verdict, report)
        }
        (base, new) => {
            let reasons: Vec<String> = [base.err(), new.err()].into_iter().flatten().collect();
            (Verdict::Undecided, json!({ "reasons": reasons }))
        }
    };
    report["verdict"] = json!(verdict.name());
    println!("{report}");
    verdict
}

/// One direction of timed records: `(sent_us, received_us)` per record that arrived.
#[derive(Default)]
struct Series {
    samples: Vec<(u64, u64)>,
    bytes_lost: u64,
    bytes_repeated: u64,
    error: Option<String>,
}

impl Series {
    /// Time from `reference_us` to the first record sent after the fault that arrived.
    fn recovery_ms(&self, fault_us: u64, reference_us: u64) -> Option<f64> {
        self.samples
            .iter()
            .find(|(sent, received)| *sent >= fault_us && *received >= reference_us)
            .map(|(_, received)| (received - reference_us) as f64 / 1000.0)
    }

    fn report(&self) -> Value {
        let mut latencies: Vec<f64> = self
            .samples
            .iter()
            .map(|(sent, received)| received.saturating_sub(*sent) as f64 / 1000.0)
            .collect();
        latencies.sort_by(f64::total_cmp);
        let at = |quantile: f64| percentile(&latencies, quantile);
        json!({
            "n": latencies.len(),
            "p50Ms": at(0.50),
            "p95Ms": at(0.95),
            "p99Ms": at(0.99),
            "bytesLost": self.bytes_lost,
            "bytesRepeated": self.bytes_repeated,
            "error": self.error,
        })
    }
}

#[derive(Default)]
struct Bulk {
    downloads: u64,
    bytes: u64,
    busy: Duration,
    bytes_lost: u64,
    bytes_repeated: u64,
    error: Option<String>,
}

impl Bulk {
    fn report(&self) -> Value {
        let mib = self.bytes as f64 / (1024.0 * 1024.0);
        json!({
            "downloads": self.downloads,
            "bytes": self.bytes,
            "busySecs": self.busy.as_secs_f64(),
            "mibPerSec": (self.bytes > 0).then(|| mib / self.busy.as_secs_f64()),
            "bytesLost": self.bytes_lost,
            "bytesRepeated": self.bytes_repeated,
            "error": self.error,
        })
    }
}

async fn open_exec(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    command: &str,
) -> Result<PairedExecStream, String> {
    let attached = if command == "bulk" {
        client
            .attach_exec(service, host.host_id.clone(), host.generation)
            .await
    } else {
        client
            .attach_browser(service, host.host_id.clone(), host.generation, TAB)
            .await
            .map(|tab| PairedExecStream {
                socket: tab.socket,
                lease: tab.lease,
            })
    };
    let mut stream = attached.map_err(|error| format!("{command} attach failed: {error:?}"))?;
    let start = ExecStartRequest {
        command: command.into(),
        args: Vec::new(),
        cwd: None,
        workspace_id: None,
        env: BTreeMap::new(),
        close_stdin: false,
    };
    let start = serde_json::to_string(&start).map_err(|error| error.to_string())?;
    stream
        .socket
        .send(Message::Text(start.into()))
        .await
        .map_err(|error| format!("exec start failed: {error}"))?;
    Ok(stream)
}

/// 20 keystrokes per second until `end`, then waits for the outstanding echoes. With `direct` it is
/// an error if the stream starts or ends on another path.
async fn type_keys(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    end: Instant,
    direct: bool,
) -> Series {
    let mut series = Series::default();
    let exec = match open_exec(client, service, host, "echo").await {
        Ok(exec) => exec,
        Err(error) => {
            series.error = Some(error);
            return series;
        }
    };
    let started_direct = typing_is_direct(host);
    let _lease = exec.lease;
    let (mut sink, mut source) = exec.socket.split();
    let mut tick = tokio::time::interval(KEYSTROKE_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending: HashMap<u64, u64> = HashMap::new();
    let mut buffered = Vec::new();
    let mut seq = 0u64;
    series.error = 'run: loop {
        let typing = Instant::now() < end;
        if !typing && pending.is_empty() {
            break None;
        }
        tokio::select! {
            _ = tick.tick(), if typing => {
                let mut frame = vec![EXEC_FRAME_STDIN];
                frame.extend_from_slice(format!("{seq:015}\n").as_bytes());
                pending.insert(seq, now_us());
                seq += 1;
                if let Err(error) = sink.send(Message::Binary(frame.into())).await {
                    break Some(format!("exec failed while writing: {error}"));
                }
            }
            message = source.next() => match message {
                Some(Ok(Message::Binary(data))) if data.first() == Some(&EXEC_FRAME_STDOUT) => {
                    buffered.extend_from_slice(&data[1..]);
                    while buffered.len() >= RECORD {
                        let record: Vec<u8> = buffered.drain(..RECORD).collect();
                        let number = std::str::from_utf8(&record)
                            .ok()
                            .and_then(|text| text.trim_end().parse::<u64>().ok());
                        let Some(number) = number else {
                            break 'run Some("exec output is corrupted".into());
                        };
                        match pending.remove(&number) {
                            Some(sent) => series.samples.push((sent, now_us())),
                            None => series.bytes_repeated += RECORD as u64,
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => break Some(format!("exec ended early: {text}")),
                Some(Ok(_)) => {}
                Some(Err(error)) => break Some(format!("exec failed: {error}")),
                None => break Some("exec failed: the stream closed".into()),
            },
            _ = tokio::time::sleep_until(end + DRAIN) => {
                break Some(format!("{} keystrokes were never echoed", pending.len()));
            }
        }
    };
    if direct && series.error.is_none() && !(started_direct && typing_is_direct(host)) {
        series.error = Some("was not on the direct path for the whole run".into());
    }
    series.bytes_lost = (pending.len() * RECORD) as u64;
    series
}

async fn download(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    received: &mut usize,
) -> Result<(), String> {
    let mut exec = open_exec(client, service, host, "bulk").await?;
    loop {
        match exec.socket.next().await {
            Some(Ok(Message::Binary(data))) if data.first() == Some(&EXEC_FRAME_STDOUT) => {
                let body = &data[1..];
                if body
                    .iter()
                    .enumerate()
                    .any(|(index, byte)| *byte != pattern(*received + index))
                {
                    return Err(format!("download is corrupted at byte {received}"));
                }
                *received += body.len();
            }
            Some(Ok(Message::Text(text))) => {
                return match serde_json::from_str::<ExecServerControl>(&text) {
                    Ok(ExecServerControl::Exit {
                        exit_code: Some(0), ..
                    }) => Ok(()),
                    _ => Err(format!("download ended with {text}")),
                }
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(format!("download failed: {error}")),
            None => return Err("download failed: the stream closed".into()),
        }
    }
}

/// Downloads back to back until `stop`; one cut short by `stop` counts the bytes that arrived.
async fn download_repeatedly(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    mut stop: watch::Receiver<bool>,
) -> Bulk {
    let mut bulk = Bulk::default();
    while !*stop.borrow() {
        let started = Instant::now();
        let mut received = 0usize;
        let result = tokio::select! {
            result = download(client, service, host, &mut received) => Some(result),
            _ = stop.changed() => None,
        };
        bulk.bytes += received as u64;
        bulk.busy += started.elapsed();
        match result {
            None => break,
            Some(Ok(())) if received == BULK_BYTES => bulk.downloads += 1,
            Some(Ok(())) => {
                bulk.bytes_lost = BULK_BYTES.saturating_sub(received) as u64;
                bulk.bytes_repeated = received.saturating_sub(BULK_BYTES) as u64;
                bulk.error = Some(format!("download returned {received} bytes"));
                break;
            }
            Some(Err(error)) => {
                bulk.error = Some(error);
                break;
            }
        }
    }
    bulk
}

fn be_u64(data: &[u8], from: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data[from..from + 8]);
    u64::from_be_bytes(bytes)
}

/// Output only: the far end sends timed records and this end writes nothing until `end`.
async fn watch_output(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    end: Instant,
) -> Series {
    let mut series = Series::default();
    let exec = match open_exec(client, service, host, "tick").await {
        Ok(exec) => exec,
        Err(error) => {
            series.error = Some(error);
            return series;
        }
    };
    let stop = match serde_json::to_string(&ExecClientControl::StdinEof) {
        Ok(stop) => stop,
        Err(error) => {
            series.error = Some(format!("cannot encode stdin eof: {error}"));
            return series;
        }
    };
    let _lease = exec.lease;
    let (mut sink, mut source) = exec.socket.split();
    let mut stopped = false;
    let mut buffered = Vec::new();
    let mut next = 0u64;
    series.error = 'run: loop {
        tokio::select! {
            message = source.next() => match message {
                Some(Ok(Message::Binary(data))) if data.first() == Some(&EXEC_FRAME_STDOUT) => {
                    buffered.extend_from_slice(&data[1..]);
                    while buffered.len() >= RECORD {
                        let record: Vec<u8> = buffered.drain(..RECORD).collect();
                        let (seq, sent) = (be_u64(&record, 0), be_u64(&record, 8));
                        if seq < next {
                            series.bytes_repeated += RECORD as u64;
                            continue;
                        }
                        series.bytes_lost += (seq - next) * RECORD as u64;
                        // The last record carries the total, so a lost tail counts too.
                        if sent == 0 {
                            break 'run None;
                        }
                        series.samples.push((sent, now_us()));
                        next = seq + 1;
                    }
                }
                Some(Ok(Message::Text(text))) => break Some(format!("exec ended early: {text}")),
                Some(Ok(_)) => {}
                Some(Err(error)) => break Some(format!("exec failed: {error}")),
                None => break Some("exec failed: the stream closed".into()),
            },
            _ = tokio::time::sleep_until(end), if !stopped => {
                stopped = true;
                if let Err(error) = sink.send(Message::Text(stop.clone().into())).await {
                    break Some(format!("exec failed while writing: {error}"));
                }
            }
            _ = tokio::time::sleep_until(end + DRAIN) => {
                break Some("the output stream never finished".into());
            }
        }
    };
    series
}

async fn watch_media(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    end: Instant,
    direct: bool,
) -> Series {
    let mut series = Series::default();
    let mut connection = match client
        .remote_desktop_stream_with_transport(service, host.host_id.clone(), host.generation, None)
        .await
    {
        Ok(connection) => connection,
        Err(error) => {
            series.error = Some(format!("cannot open the media stream: {error:?}"));
            return series;
        }
    };
    if direct && !matches!(connection.transport, RdBridgeTransport::Direct { .. }) {
        series.error = Some("the media stream did not use the direct path".into());
        return series;
    }
    let mut next = 0u64;
    loop {
        let message = tokio::select! {
            message = connection.socket.next() => message,
            _ = tokio::time::sleep_until(end) => break,
        };
        match message {
            Some(Ok(Message::Binary(data))) if data.len() == DATAGRAM => {
                let (seq, sent) = (be_u64(&data, 0), be_u64(&data, 8));
                if seq < next {
                    series.bytes_repeated += DATAGRAM as u64;
                    continue;
                }
                series.bytes_lost += (seq - next) * DATAGRAM as u64;
                series.samples.push((sent, now_us()));
                next = seq + 1;
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => {
                series.error = Some(format!("media stream failed: {error}"));
                break;
            }
            None => {
                series.error = Some("media stream failed: the stream closed".into());
                break;
            }
        }
    }
    series
}

async fn inject(
    fault: Fault,
    at: Instant,
    forwarder: &mut ChildStdin,
    relay: &mut Child,
    relay_command: &RelayCommand,
    fault_over: oneshot::Sender<()>,
) -> Result<Option<(u64, u64)>, String> {
    if fault == Fault::None {
        return Ok(None);
    }
    tokio::time::sleep_until(at).await;
    let injected = now_us();
    let mut restored = injected;
    match fault {
        Fault::None => {}
        Fault::Close => forwarder
            .write_all(b"cut\n")
            .await
            .map_err(|error| format!("cannot cut the connections: {error}"))?,
        Fault::Blackhole(secs) => {
            control("blackhole-on").await?;
            tokio::time::sleep(Duration::from_secs(secs)).await;
            control("blackhole-off").await?;
            restored = now_us();
        }
        Fault::AddressChange => control("address-change").await?,
        Fault::RelayRestart => {
            relay
                .kill()
                .await
                .map_err(|error| format!("cannot stop the relay: {error}"))?;
            *relay = relay_command.spawn()?;
        }
    }
    // Nobody listens when the run has no silent stream.
    let _ = fault_over.send(());
    Ok(Some((injected, restored)))
}

/// One keystroke on a stream that stayed silent across the fault, sent once the fault is over.
/// Returns when the echo arrived.
async fn probe_idle(
    mut exec: PairedExecStream,
    fault_over: oneshot::Receiver<()>,
) -> Result<u64, String> {
    fault_over.await.map_err(|_| "the fault was not injected")?;
    let record = b"000000000000000\n";
    let mut frame = vec![EXEC_FRAME_STDIN];
    frame.extend_from_slice(record);
    let probe = async {
        exec.socket
            .send(Message::Binary(frame.into()))
            .await
            .map_err(|error| format!("write failed: {error}"))?;
        let mut echoed = Vec::new();
        while echoed.len() < RECORD {
            match exec.socket.next().await {
                Some(Ok(Message::Binary(data))) if data.first() == Some(&EXEC_FRAME_STDOUT) => {
                    echoed.extend_from_slice(&data[1..]);
                }
                Some(Ok(Message::Text(text))) => return Err(format!("ended early: {text}")),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(format!("failed: {error}")),
                None => return Err("the stream closed".into()),
            }
        }
        if echoed != record {
            return Err("the echo differs from what was sent".into());
        }
        Ok::<_, String>(now_us())
    };
    tokio::time::timeout(DRAIN, probe)
        .await
        .map_err(|_| "no echo within 30s".to_string())?
}

async fn control(action: &str) -> Result<(), String> {
    let status = Command::new("bash")
        .arg(env("RPQ_CTL")?)
        .args(["ctl", action])
        .status()
        .await
        .map_err(|error| format!("netem.sh ctl {action}: {error}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("netem.sh ctl {action} exited with {status}"))
}

async fn run_once(bench: &mut Bench, plan: &Plan, loss: u64) -> Value {
    if plan.fault == Fault::RelayRestart {
        let age = Duration::from_micros(now_us().saturating_sub(bench.link_up_since_us));
        tokio::time::sleep(HEALTHY_LINK.saturating_sub(age)).await;
    }
    while bench.host_events.try_recv().is_ok() {}
    let idle = if plan.channels().contains(&"idle") {
        Some(open_exec(&bench.client, &bench.service, &bench.host, "echo").await)
    } else {
        None
    };
    let direct = plan.workload.is_direct();
    let echo_on_direct = direct && !plan.workload.has_media();
    let relayed_before = if echo_on_direct && plan.workload.has_bulk() {
        Some(relayed_bytes(&mut bench.forwarder, &mut bench.forwarder_replies).await)
    } else {
        None
    };
    let (fault_over, after_fault) = oneshot::channel();
    let (fault_at, length) = plan.timing();
    let started = Instant::now();
    let end = started + length;
    let Bench {
        client,
        service,
        host,
        forwarder,
        forwarder_replies,
        relay,
        relay_command,
        ..
    } = bench;
    let (client, service, host) = (&*client, &*service, &*host);
    let was_direct = GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id).is_some();
    let (stop, stopped) = watch::channel(false);
    let typing = async {
        if plan.workload == Workload::Media {
            return None;
        }
        let series = type_keys(client, service, host, end, echo_on_direct).await;
        stop.send_replace(true);
        Some(series)
    };
    let viewing = async {
        if plan.workload.has_media() {
            Some(watch_media(client, service, host, end, direct).await)
        } else {
            None
        }
    };
    let downloading = async {
        if plan.workload.has_bulk() {
            Some(download_repeatedly(client, service, host, stopped).await)
        } else {
            None
        }
    };
    let watching = async {
        if plan.channels().contains(&"output") {
            Some(watch_output(client, service, host, end).await)
        } else {
            None
        }
    };
    let probing = async {
        match idle {
            Some(Ok(exec)) => Some(probe_idle(exec, after_fault).await),
            Some(Err(error)) => Some(Err(error)),
            None => None,
        }
    };
    let (typed, media, output, bulk, idle, fault) = tokio::join!(
        typing,
        viewing,
        watching,
        downloading,
        probing,
        inject(
            plan.fault,
            started + fault_at,
            forwarder,
            relay,
            relay_command,
            fault_over,
        ),
    );

    let mut errors: Vec<String> = Vec::new();
    let fault_times = fault.unwrap_or_else(|error| {
        errors.push(error);
        None
    });
    let fault_us = fault_times.map(|(injected, _)| injected);
    // A restarted relay is measured from the host's control link being admitted again.
    let mut link_up = None;
    while let Ok(event) = bench.host_events.try_recv() {
        if event["event"] == "link" && event["up"] == true {
            let at = event["atUs"].as_u64().unwrap_or_else(now_us);
            bench.link_up_since_us = at;
            link_up.get_or_insert(at);
        }
    }
    let reference_us = match plan.fault {
        Fault::RelayRestart => link_up,
        _ => fault_times.map(|(_, restored)| restored),
    };
    if direct && !(was_direct && GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id).is_some()) {
        errors.push("the direct path was not up for the whole run".into());
    }
    if let (Some(before), Some(bulk)) = (relayed_before, &bulk) {
        let relayed = match before {
            Ok(before) => relayed_bytes(forwarder, forwarder_replies)
                .await
                .map(|after| after.saturating_sub(before)),
            Err(error) => Err(error),
        };
        match relayed {
            // Pings and requests may use the relay; a single download chunk is over this limit.
            Ok(relayed) if relayed > bulk.bytes / 10 + 8192 => errors.push(format!(
                "bulk: the relay carried {relayed} bytes of a run that received {}",
                bulk.bytes
            )),
            Ok(_) => {}
            Err(error) => errors.push(error),
        }
    }

    let mut document = json!({ "route": if direct { "direct" } else { "relay" } });
    let mut recovery = serde_json::Map::new();
    let (mut lost, mut repeated) = (0u64, 0u64);
    for (name, series) in [("typing", &typed), ("media", &media), ("output", &output)] {
        let Some(series) = series else { continue };
        let report = series.report();
        // The first section (keystrokes when there are any) gives the run's headline numbers.
        if document.get("p50Ms").is_none() {
            for key in ["p50Ms", "p95Ms", "p99Ms"] {
                document[key] = report[key].clone();
            }
        }
        errors.extend(series.error.iter().map(|error| format!("{name}: {error}")));
        if series.samples.is_empty() {
            errors.push(format!("{name}: nothing arrived"));
        }
        if plan.fault != Fault::None {
            let recovered = fault_us
                .zip(reference_us)
                .and_then(|(fault, reference)| series.recovery_ms(fault, reference));
            if recovered.is_none() {
                errors.push(format!("{name}: did not recover after the fault"));
            }
            recovery.insert(name.to_owned(), json!(recovered));
        }
        lost += series.bytes_lost;
        repeated += series.bytes_repeated;
        document[name] = report;
    }
    if let Some(bulk) = &bulk {
        errors.extend(bulk.error.iter().map(|error| format!("bulk: {error}")));
        // Under loss a run's transfer may still wait behind what the previous run left in flight.
        if bulk.bytes == 0 && loss == 0 {
            errors.push("bulk: nothing arrived".into());
        }
        lost += bulk.bytes_lost;
        repeated += bulk.bytes_repeated;
        document["bulk"] = bulk.report();
    }
    match idle {
        Some(Ok(echoed_us)) => {
            let recovered =
                reference_us.map(|reference| echoed_us.saturating_sub(reference) as f64 / 1000.0);
            if recovered.is_none() {
                errors.push("idle: did not recover after the fault".into());
            }
            recovery.insert("idle".to_owned(), json!(recovered));
        }
        Some(Err(error)) => errors.push(format!("idle: {error}")),
        None => {}
    }
    if lost > 0 || repeated > 0 {
        errors.push(format!("{lost} bytes lost, {repeated} bytes repeated"));
    }
    document["recoveryMs"] = json!(recovery.values().filter_map(Value::as_f64).reduce(f64::max));
    document["recovery"] = Value::Object(recovery);
    document["linkReconnectMs"] = json!(fault_us
        .zip(link_up)
        .map(|(fault, up)| up.saturating_sub(fault) as f64 / 1000.0));
    document["bytesLost"] = json!(lost);
    document["bytesRepeated"] = json!(repeated);
    document["ok"] = json!(errors.is_empty());
    document["errors"] = json!(errors);
    document
}
