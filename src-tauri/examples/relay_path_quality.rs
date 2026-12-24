//! Bad-network benchmark of the paired relay path (plan relay-path-quality, todo 6).
//! `scripts/relay-perf/netem.sh` runs it inside its client network namespace; it starts a real
//! `ferryx-relay` in the relay namespace and, in the host namespace, itself as `host`.
//!
//! The host role is the real token-mode `RelayClient` in front of the real gateway router, with
//! two test routes: an `execV1` stream that echoes stdin or sends a patterned 8 MiB body, and a
//! media stream on the remote desktop route. The client role pairs through the relay and drives
//! the paired-host client. Only library API present at b8360fa86 is used, so the same file
//! measures the base revision and later ones.
//!
//! Flags: `--workload echo|echo+bulk|media|direct` (default echo), `--fault none|close|
//! blackhole SECS|address-change|relay-restart` (default none), `--runs N` (20), `--secs N` (10),
//! `--out DIR`. One JSON document per run; a run that lost or repeated a byte, ended early or did
//! not recover is `"ok": false` and makes the process exit 1.
//!
//! `recoveryMs` counts from the fault, from the path being restored for `blackhole`, and from
//! the host's control link being admitted again for `relay-restart` (that link's own reconnect
//! is `linkReconnectMs`). Fault runs also hold a silent stream across the fault and probe it
//! afterwards.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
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
use ferryx_lib::paired_host::client::{MachineClient, PairedExecStream, RdBridgeTransport};
use ferryx_lib::paired_host::direct_route::GLOBAL_DIRECT_ROUTES;
use ferryx_lib::paired_host::direct_trust::{self, DirectTrustStore};
use ferryx_lib::paired_host::inventory::HostView;
use ferryx_lib::paired_host::service::{PairRequest, PairedHostService, Secret};
use ferryx_lib::remote::auth::{
    load_or_generate_machine_identity, DeviceAccessScope, DevicePermission,
};
use ferryx_lib::remote::exec_api::{
    ExecServerControl, ExecStartRequest, EXEC_CAPABILITY, EXEC_CHUNK_MAX_BYTES, EXEC_FRAME_STDIN,
    EXEC_FRAME_STDOUT,
};
use ferryx_lib::remote::relay_client::{set_allow_insecure_relay, RelayClient};
use ferryx_lib::remote::server::create_remote_router;
use ferryx_lib::remote::state::RemoteGatewayState;
use ferryx_lib::terminal::TerminalService;
use ferryx_lib::worktree::WorkspaceRegistry;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;

const RELAY_PORT: u16 = 8787;
/// One keystroke record: a 15-digit sequence number and a newline.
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
const EXIT_USAGE: i32 = 64;

#[tokio::main]
async fn main() {
    ferryx_lib::install_crypto_provider();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("host") => host(&args[1..]).await.map(|()| true),
        _ => match Plan::parse(&args) {
            Ok(plan) => bench(plan).await,
            Err(error) => {
                eprintln!("relay_path_quality: {error}");
                std::process::exit(EXIT_USAGE);
            }
        },
    };
    match outcome {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("relay_path_quality: {error}");
            std::process::exit(1);
        }
    }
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
    let token = flag(args, "--token").ok_or("host needs --token")?;
    let dir = ferryx_foundation::remote_paths::canonical_remote_dir()
        .ok_or("cannot resolve the host data directory")?;
    private_dir(&dir)?;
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
        .route("/api/v1/remote-desktop/stream", get(media_route))
        .fallback_service(real);
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });

    let client = RelayClient::with_gateway(relay, token, gateway.to_string())
        .with_machine_id(identity.machine_id.clone())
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
    let pairing = client
        .pairing_coordinator()
        .generate_scoped_pairing(
            Duration::from_secs(120),
            DevicePermission::Control,
            DeviceAccessScope::Machine,
        )
        .await?;
    println!(
        "{}",
        json!({
            "event": "ready",
            "atUs": now_us(),
            "pin": pairing.pin,
            "machineId": identity.machine_id,
            "publicKey": identity.public_key,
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

/// The real capability document plus `execV1`: the library offers no public way to give the
/// real gateway the machine services its own exec route needs.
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
    list.push(json!(EXEC_CAPABILITY));
    parts.headers.remove(CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(document.to_string()))
}

async fn exec_route(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(serve_exec)
}

/// `echo` returns stdin as stdout until stdin ends; `bulk` sends [`BULK_BYTES`] of pattern.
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
    Direct,
}

impl Workload {
    fn name(self) -> &'static str {
        match self {
            Self::Echo => "echo",
            Self::EchoBulk => "echo+bulk",
            Self::Media => "media",
            Self::Direct => "direct",
        }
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

/// The client namespace's loopback hop to the relay. Pairing accepts plain HTTP only on
/// loopback, and dropping the piped connections is the `close` fault.
struct Forwarder {
    port: u16,
    cut: watch::Sender<u64>,
}

async fn forwarder(upstream: String) -> Result<Forwarder, String> {
    let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .map_err(|error| format!("cannot bind the forwarder: {error}"))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("forwarder address: {error}"))?
        .port();
    let (cut, cuts) = watch::channel(0u64);
    tokio::spawn(async move {
        loop {
            let mut inbound = match listener.accept().await {
                Ok((inbound, _)) => inbound,
                Err(error) => return eprintln!("forwarder: accept failed: {error}"),
            };
            let mut cuts = cuts.clone();
            cuts.mark_unchanged();
            let upstream = upstream.clone();
            tokio::spawn(async move {
                let piped = async {
                    let mut outbound = TcpStream::connect(&upstream).await?;
                    inbound.set_nodelay(true)?;
                    outbound.set_nodelay(true)?;
                    tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await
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
    Ok(Forwarder { port, cut })
}

struct Bench {
    client: MachineClient,
    service: PairedHostService,
    host: HostView,
    forwarder: Forwarder,
    relay: Child,
    relay_command: RelayCommand,
    host_events: mpsc::UnboundedReceiver<Value>,
    link_up_since_us: u64,
    /// Kept so the host process lives as long as the bench.
    _host_process: Child,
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
            .env("HOME", &self.home)
            .env_remove("FERRYX_DATA_DIR")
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
    let mut command = in_netns(&env("RPQ_HOST_PID")?, &exe);
    command
        .arg("host")
        .args([
            "--relay",
            &format!("http://{}:{RELAY_PORT}", env("RPQ_HOST_RELAY_IP")?),
        ])
        .args(["--token", &relay_command.token])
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
    let direct = plan.workload == Workload::Direct;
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

    let forwarder = forwarder(format!("{}:{RELAY_PORT}", env("RPQ_RELAY_IP")?)).await?;
    let service = PairedHostService::open(work.join("client/paired"));
    let host = service
        .pair(PairRequest {
            relay_origin: format!("http://127.0.0.1:{}", forwarder.port),
            pin: Secret(text("pin")?),
            display_label: "netem-host".into(),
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
    Ok(Bench {
        client,
        service,
        host,
        forwarder,
        relay,
        relay_command,
        host_events,
        link_up_since_us: ready["atUs"].as_u64().unwrap_or_else(now_us),
        _host_process: host_process,
    })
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
            .remote_desktop_stream_with_transport(service, host.host_id.clone(), host.generation)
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

async fn bench(plan: Plan) -> Result<bool, String> {
    let loss: u64 = env("RPQ_LOSS")?
        .parse()
        .map_err(|_| "RPQ_LOSS is not a number")?;
    let revision = env("RPQ_REVISION")?;
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map_err(|error| format!("cannot read the kernel release: {error}"))?;
    std::fs::create_dir_all(&plan.out)
        .map_err(|error| format!("cannot create {}: {error}", plan.out.display()))?;
    let mut bench = setup(&plan).await?;
    let mut all_passed = true;
    for run in 1..=plan.runs {
        let mut document = run_once(&mut bench, &plan).await;
        document["workload"] = json!(plan.workload.name());
        document["fault"] = json!(plan.fault.name());
        document["lossPct"] = json!(loss);
        document["run"] = json!(run);
        document["revision"] = json!(revision);
        document["kernel"] = json!(kernel.trim());
        all_passed &= document["ok"] == json!(true);
        let path = plan.out.join(format!(
            "{}-loss{loss}-{}-run{run:02}.json",
            plan.workload.name(),
            plan.fault.name()
        ));
        let partial = path.with_extension("partial");
        std::fs::write(&partial, format!("{document:#}\n"))
            .and_then(|()| std::fs::rename(&partial, &path))
            .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
        println!("{document}");
    }
    Ok(all_passed)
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
        // Nearest-rank percentile.
        let at = |quantile: f64| {
            let rank = (quantile * latencies.len() as f64).ceil() as usize;
            latencies.get(rank.saturating_sub(1)).copied()
        };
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
    busy: Duration,
    bytes_lost: u64,
    bytes_repeated: u64,
    error: Option<String>,
}

impl Bulk {
    fn report(&self) -> Value {
        let mib = (self.downloads * BULK_BYTES as u64) as f64 / (1024.0 * 1024.0);
        json!({
            "downloads": self.downloads,
            "mibPerSec": (self.downloads > 0).then(|| mib / self.busy.as_secs_f64()),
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
    let mut stream = client
        .attach_exec(service, host.host_id.clone(), host.generation)
        .await
        .map_err(|error| format!("exec attach failed: {error:?}"))?;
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

/// 20 keystrokes per second until `end`, then waits for the outstanding echoes.
async fn type_keys(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    end: Instant,
) -> Series {
    let mut series = Series::default();
    let exec = match open_exec(client, service, host, "echo").await {
        Ok(exec) => exec,
        Err(error) => {
            series.error = Some(error);
            return series;
        }
    };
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
    series.bytes_lost = (pending.len() * RECORD) as u64;
    series
}

async fn download(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
) -> Result<usize, String> {
    let mut exec = open_exec(client, service, host, "bulk").await?;
    let mut received = 0usize;
    loop {
        match exec.socket.next().await {
            Some(Ok(Message::Binary(data))) if data.first() == Some(&EXEC_FRAME_STDOUT) => {
                let body = &data[1..];
                if body
                    .iter()
                    .enumerate()
                    .any(|(index, byte)| *byte != pattern(received + index))
                {
                    return Err(format!("download is corrupted at byte {received}"));
                }
                received += body.len();
            }
            Some(Ok(Message::Text(text))) => {
                return match serde_json::from_str::<ExecServerControl>(&text) {
                    Ok(ExecServerControl::Exit {
                        exit_code: Some(0), ..
                    }) => Ok(received),
                    _ => Err(format!("download ended with {text}")),
                }
            }
            Some(Ok(_)) => {}
            Some(Err(error)) => return Err(format!("download failed: {error}")),
            None => return Err("download failed: the stream closed".into()),
        }
    }
}

/// Downloads back to back until `stop`; a download cut short by `stop` is not counted.
async fn download_repeatedly(
    client: &MachineClient,
    service: &PairedHostService,
    host: &HostView,
    mut stop: watch::Receiver<bool>,
) -> Bulk {
    let mut bulk = Bulk::default();
    while !*stop.borrow() {
        let started = Instant::now();
        let result = tokio::select! {
            result = download(client, service, host) => result,
            _ = stop.changed() => break,
        };
        match result {
            Ok(received) if received == BULK_BYTES => {
                bulk.downloads += 1;
                bulk.busy += started.elapsed();
            }
            Ok(received) => {
                bulk.bytes_lost = BULK_BYTES.saturating_sub(received) as u64;
                bulk.bytes_repeated = received.saturating_sub(BULK_BYTES) as u64;
                bulk.error = Some(format!("download returned {received} bytes"));
                break;
            }
            Err(error) => {
                bulk.error = Some(error);
                break;
            }
        }
    }
    bulk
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
        .remote_desktop_stream_with_transport(service, host.host_id.clone(), host.generation)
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
                let field = |from: usize| {
                    let mut bytes = [0u8; 8];
                    bytes.copy_from_slice(&data[from..from + 8]);
                    u64::from_be_bytes(bytes)
                };
                let (seq, sent) = (field(0), field(8));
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
    forwarder: &Forwarder,
    relay: &mut Child,
    relay_command: &RelayCommand,
) -> Result<Option<(u64, u64)>, String> {
    if fault == Fault::None {
        return Ok(None);
    }
    tokio::time::sleep_until(at).await;
    let injected = now_us();
    let mut restored = injected;
    match fault {
        Fault::None => {}
        Fault::Close => forwarder.cut.send_modify(|cuts| *cuts += 1),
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
    Ok(Some((injected, restored)))
}

async fn probe_idle(mut exec: PairedExecStream) -> Result<f64, String> {
    let record = b"000000000000000\n";
    let mut frame = vec![EXEC_FRAME_STDIN];
    frame.extend_from_slice(record);
    let sent = Instant::now();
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
        Ok::<_, String>(sent.elapsed().as_secs_f64() * 1000.0)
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

async fn run_once(bench: &mut Bench, plan: &Plan) -> Value {
    if plan.fault == Fault::RelayRestart {
        let age = Duration::from_micros(now_us().saturating_sub(bench.link_up_since_us));
        tokio::time::sleep(HEALTHY_LINK.saturating_sub(age)).await;
    }
    while bench.host_events.try_recv().is_ok() {}
    let idle = if plan.fault == Fault::None {
        None
    } else {
        Some(open_exec(&bench.client, &bench.service, &bench.host, "echo").await)
    };
    let (fault_at, length) = plan.timing();
    let started = Instant::now();
    let end = started + length;
    let Bench {
        client,
        service,
        host,
        forwarder,
        relay,
        relay_command,
        ..
    } = bench;
    let (client, service, host) = (&*client, &*service, &*host);
    let direct = plan.workload == Workload::Direct;
    let was_direct = GLOBAL_DIRECT_ROUTES.direct_for(&host.host_id).is_some();
    let (stop, stopped) = watch::channel(false);
    let typing = async {
        if plan.workload == Workload::Media {
            return None;
        }
        let series = type_keys(client, service, host, end).await;
        stop.send_replace(true);
        Some(series)
    };
    let viewing = async {
        match plan.workload {
            Workload::Media | Workload::Direct => {
                Some(watch_media(client, service, host, end, direct).await)
            }
            Workload::Echo | Workload::EchoBulk => None,
        }
    };
    let downloading = async {
        if plan.workload == Workload::EchoBulk {
            Some(download_repeatedly(client, service, host, stopped).await)
        } else {
            None
        }
    };
    let (echo, media, bulk, fault) = tokio::join!(
        typing,
        viewing,
        downloading,
        inject(plan.fault, started + fault_at, forwarder, relay, relay_command),
    );

    let mut errors: Vec<String> = Vec::new();
    let fault_times = fault.unwrap_or_else(|error| {
        errors.push(error);
        None
    });
    let fault_us = fault_times.map(|(injected, _)| injected);
    let idle = match idle {
        Some(Ok(exec)) => Some(probe_idle(exec).await),
        Some(Err(error)) => Some(Err(error)),
        None => None,
    };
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

    let mut document = json!({ "route": if direct { "direct" } else { "relay" } });
    let mut recoveries = Vec::new();
    let (mut lost, mut repeated) = (0u64, 0u64);
    for (name, series) in [("echo", &echo), ("media", &media)] {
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
            match fault_us
                .zip(reference_us)
                .and_then(|(fault, reference)| series.recovery_ms(fault, reference))
            {
                Some(recovery) => recoveries.push(recovery),
                None => errors.push(format!("{name}: did not recover after the fault")),
            }
        }
        lost += series.bytes_lost;
        repeated += series.bytes_repeated;
        document[name] = report;
    }
    if let Some(bulk) = &bulk {
        errors.extend(bulk.error.iter().map(|error| format!("bulk: {error}")));
        if bulk.downloads == 0 {
            errors.push("bulk: no download finished".into());
        }
        lost += bulk.bytes_lost;
        repeated += bulk.bytes_repeated;
        document["bulk"] = bulk.report();
    }
    if let Some(idle) = idle {
        match idle {
            Ok(probe_ms) => document["idleProbeMs"] = json!(probe_ms),
            Err(error) => errors.push(format!("idle: {error}")),
        }
    }
    if lost > 0 || repeated > 0 {
        errors.push(format!("{lost} bytes lost, {repeated} bytes repeated"));
    }
    document["recoveryMs"] = json!(recoveries.iter().copied().reduce(f64::max));
    document["linkReconnectMs"] = json!(fault_us
        .zip(link_up)
        .map(|(fault, up)| up.saturating_sub(fault) as f64 / 1000.0));
    document["bytesLost"] = json!(lost);
    document["bytesRepeated"] = json!(repeated);
    document["ok"] = json!(errors.is_empty());
    document["errors"] = json!(errors);
    document
}
