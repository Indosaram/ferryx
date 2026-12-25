//! Relay perf harness (plan relay-perf-wave2, todo 1). `scripts/relay-perf/run.sh` drives it on a
//! Linux build host that reaches a firewalled staging relay through an SSH local forward, or with
//! `--topology` against a control relay and a data node on that host.
//!
//!   cargo run --release --example relay_perf --no-default-features --features server -- <mode> [--flag value ...]
//!
//! Modes:
//! - `daemon`: a harness daemon. The real token-mode `RelayClient` tunnels the relay's sessions to
//!   an in-process synthetic gateway that serves `GET /api/v1/devices` (the relay's device-token
//!   check), an 8 MiB-class `GET /api/v1/capabilities` body (identity or chunked framing, chosen
//!   per request by the `x-relay-perf-framing` header) and a terminal WebSocket that echoes probe
//!   messages, discards client data and streams paced output on request. Prints `READY` once the
//!   relay accepted the control channel. Without `--advertise-ws-bridge` it sets
//!   `FERRYX_RELAY_WS_BRIDGE=0`, so the daemon omits the ws-bridge capability and the relay keeps
//!   the duplex bridge. `--gateway-thread` runs the synthetic gateway on its own OS thread named
//!   [`GATEWAY_THREAD`], so `run.sh --split-gateway` can tell its CPU from the relay client's.
//!   `--identity` signs in with a fresh machine key, enrolled with the token, and follows the home
//!   relay that control assigns.
//! - `probe`: waits (bounded) for the relay's `/healthz`; exits 3 with `relay not reachable`.
//! - `m1`: timed GETs of the capabilities body through the relay; one JSON line per run.
//! - `truncated`: one identity GET, one GET whose gateway connection fails after 1 MiB of a
//!   chunked body, then one more identity GET; one JSON line saying whether the client saw the
//!   body abort and whether the next request ran on a fresh data channel.
//! - `m2`: paced terminal streams inside end-to-end sessions with a 10 Hz echo RTT probe; one JSON
//!   line per run.
//! - `topology`: paired samples of one relay, a data node dialed directly and the same node behind
//!   the canonical relay, then a session ramp on the node; see `relay_perf/topology.rs`.
//! - `summarize`: joins the client JSON lines with the relay, daemon and socket samples into one
//!   JSON document with per-run rows, medians and p95.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message as GatewayMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ferryx_foundation::remote_paths::canonical_remote_dir;
use ferryx_lib::paired_host::attach::attach_relay_session;
use ferryx_lib::remote::attach_identity::{
    load_or_generate_attach_identity, load_or_generate_canonical_attach_identity,
};
use ferryx_lib::remote::auth::{AuthManager, DeviceAccessScope, DevicePermission, MachineIdentity};
use ferryx_lib::remote::relay_client::RelayClient;
use ferryx_lib::remote::session_transport::proxy_secure_to_gateway;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::DuplexStream;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_tungstenite::WebSocketStream;

#[path = "relay_perf/topology.rs"]
mod topology;

/// The relay caps one proxied response at 8 MiB including the head and any chunk framing
/// (`MAX_HTTP_SIZE` in `relay_server.rs`), so the body leaves room for both.
const BODY_BYTES: usize = 8 * 1024 * 1024 - 64 * 1024;
const CHUNK_BYTES: usize = 64 * 1024;
const FRAMING_HEADER: &str = "x-relay-perf-framing";
/// Names the gateway TCP connection (its peer port) that served a request: one per relay data
/// channel, so two requests on one pooled channel share it.
const CONN_HEADER: &str = "x-relay-perf-conn";
/// The `truncated` framing sends this much of a chunked body, then fails the connection.
const TRUNCATE_AFTER_BYTES: usize = 1024 * 1024;
const TERMINAL_ID: &str = "relay-perf";
/// Name of the synthetic gateway's thread under `--gateway-thread`; `run.sh` sums the CPU of the
/// daemon's threads with this name (at most 15 bytes, the kernel's `comm` limit).
const GATEWAY_THREAD: &str = "relay-perf-gw";
const MIB: f64 = 1024.0 * 1024.0;
/// Samples are taken every 200 ms; a window closes on the first sample at or after its end.
const SAMPLE_SLACK_MS: u64 = 600;
/// The idle RSS baseline is the median over this span right before a run starts.
const IDLE_WINDOW_MS: u64 = 1000;

/// Exit status for "the relay could not be reached"; `run.sh` reports it as such.
const EXIT_UNREACHABLE: i32 = 3;

#[derive(Debug)]
struct Failure {
    code: i32,
    message: String,
}

impl Failure {
    fn unreachable(message: String) -> Self {
        Self {
            code: EXIT_UNREACHABLE,
            message: format!("relay not reachable: {message}"),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { code: 1, message }
    }
}

type Outcome = Result<(), Failure>;

struct Args {
    values: HashMap<String, String>,
    flags: HashSet<String>,
}

impl Args {
    fn parse(raw: &[String]) -> Result<Self, String> {
        let mut values = HashMap::new();
        let mut flags = HashSet::new();
        let mut index = 0;
        while index < raw.len() {
            let key = raw[index]
                .strip_prefix("--")
                .ok_or_else(|| format!("unexpected argument {:?}", raw[index]))?;
            match raw.get(index + 1) {
                Some(value) if !value.starts_with("--") => {
                    values.insert(key.to_owned(), value.clone());
                    index += 2;
                }
                _ => {
                    flags.insert(key.to_owned());
                    index += 1;
                }
            }
        }
        Ok(Self { values, flags })
    }

    fn text(&self, key: &str) -> Result<&str, String> {
        self.values
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| format!("missing --{key}"))
    }

    fn number<T: FromStr>(&self, key: &str, default: T) -> Result<T, String> {
        match self.values.get(key) {
            None => Ok(default),
            Some(value) => value
                .parse()
                .map_err(|_| format!("invalid --{key} {value:?}")),
        }
    }

    fn flag(&self, key: &str) -> bool {
        self.flags.contains(key)
    }

    fn token(&self) -> Result<String, String> {
        let path = self.text("token-file")?;
        let token = std::fs::read_to_string(path)
            .map_err(|err| format!("cannot read --token-file {path}: {err}"))?
            .trim()
            .to_owned();
        if token.is_empty() {
            return Err(format!("--token-file {path} is empty"));
        }
        Ok(token)
    }

    fn relay(&self) -> Result<String, String> {
        Ok(self.text("relay")?.trim_end_matches('/').to_owned())
    }
}

#[tokio::main]
async fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let Some((mode, rest)) = raw.split_first() else {
        eprintln!(
            "usage: relay_perf <daemon|probe|m1|truncated|m2|topology|summarize> [--flag value]"
        );
        std::process::exit(2);
    };
    let outcome = match Args::parse(rest) {
        Err(message) => Err(Failure { code: 2, message }),
        Ok(args) => match mode.as_str() {
            "daemon" => daemon(&args).await,
            "probe" => probe(&args).await,
            "m1" => m1(&args).await,
            "truncated" => truncated(&args).await,
            "m2" => m2(&args).await,
            "topology" => topology::run(&args).await,
            "summarize" => summarize(&args),
            other => Err(Failure {
                code: 2,
                message: format!("unknown mode {other:?}"),
            }),
        },
    };
    if let Err(failure) = outcome {
        eprintln!("relay_perf {mode}: {}", failure.message);
        std::process::exit(failure.code);
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[derive(Clone)]
struct Gateway {
    token: Arc<str>,
    body: Bytes,
}

fn authorized(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| value == token)
}

async fn devices(State(gateway): State<Gateway>, headers: HeaderMap) -> Response {
    if !authorized(&headers, &gateway.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    Json(json!([])).into_response()
}

async fn capabilities(
    State(gateway): State<Gateway>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &gateway.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let framing = headers
        .get(FRAMING_HEADER)
        .map(|value| value.as_bytes())
        .unwrap_or_default();
    let head = [
        (CONTENT_TYPE.as_str(), "application/octet-stream".to_owned()),
        (CONN_HEADER, peer.port().to_string()),
    ];
    let body = gateway.body.clone();
    let len = match framing {
        b"chunked" => body.len(),
        b"truncated" => TRUNCATE_AFTER_BYTES,
        _ => return (head, body).into_response(),
    };
    // A stream without a size hint goes out with `Transfer-Encoding: chunked`; a failed stream
    // makes the gateway drop the connection mid-body, as a host lost mid-response would.
    let chunks = (0..len)
        .step_by(CHUNK_BYTES)
        .map(move |start| Ok(body.slice(start..(start + CHUNK_BYTES).min(len))))
        .chain(
            (len < BODY_BYTES).then(|| Err(std::io::Error::other("harness: host lost mid-body"))),
        );
    (head, Body::from_stream(futures_util::stream::iter(chunks))).into_response()
}

async fn terminal(
    State(gateway): State<Gateway>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !authorized(&headers, &gateway.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(serve_terminal)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamSpec {
    bytes_per_sec: u64,
    msg_bytes: usize,
    secs: u64,
    /// Sends this many bytes as fast as the socket takes them, instead of the paced stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unpaced_bytes: Option<u64>,
}

/// Text `start {json}` begins an output stream, Text `p <seq>` is echoed at once, Binary is
/// discarded. Output and echoes share one writer, as a real terminal's do.
async fn serve_terminal(socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<GatewayMessage>(64);
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    let mut source = None;
    while let Some(Ok(message)) = stream.next().await {
        match message {
            GatewayMessage::Text(text) => {
                let text = text.as_str();
                if let Some(spec) = text.strip_prefix("start ") {
                    let Ok(spec) = serde_json::from_str::<StreamSpec>(spec) else {
                        break;
                    };
                    if spec.msg_bytes == 0 || spec.bytes_per_sec == 0 {
                        break;
                    }
                    if let Some(previous) =
                        source.replace(tokio::spawn(run_source(tx.clone(), spec)))
                    {
                        previous.abort();
                    }
                } else if text.starts_with("p ")
                    && tx
                        .send(GatewayMessage::Text(text.to_owned().into()))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            GatewayMessage::Close(_) => break,
            _ => {}
        }
    }
    if let Some(source) = source {
        source.abort();
    }
    drop(tx);
    let _ = writer.await;
}

async fn run_source(tx: mpsc::Sender<GatewayMessage>, spec: StreamSpec) {
    let payload = Bytes::from(vec![0x5a; spec.msg_bytes]);
    let paced_bytes = spec.bytes_per_sec * spec.secs;
    let total = spec.unpaced_bytes.unwrap_or(paced_bytes) / spec.msg_bytes as u64;
    let per_sec = spec.bytes_per_sec as f64 / spec.msg_bytes as f64;
    let started = tokio::time::Instant::now();
    // Not more often than messages are due, so that a thousand slow streams stay cheap.
    let every = (1.0 / per_sec).clamp(0.005, 0.1);
    let mut tick = tokio::time::interval(Duration::from_secs_f64(every));
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut sent = 0u64;
    while sent < total {
        let due = if spec.unpaced_bytes.is_some() {
            total
        } else {
            tick.tick().await;
            ((started.elapsed().as_secs_f64() * per_sec) as u64).min(total)
        };
        while sent < due {
            if tx
                .send(GatewayMessage::Binary(payload.clone()))
                .await
                .is_err()
            {
                return;
            }
            sent += 1;
        }
    }
    let done = format!("done {}", sent * spec.msg_bytes as u64);
    let _ = tx.send(GatewayMessage::Text(done.into())).await;
}

/// A machine key that lives as long as this process.
fn fresh_identity(machine_id: String) -> MachineIdentity {
    let key = ed25519_dalek::SigningKey::from_bytes(&rand::random());
    MachineIdentity {
        display_name: machine_id.clone(),
        machine_id,
        public_key: STANDARD.encode(key.verifying_key().to_bytes()),
        private_key: STANDARD.encode(key.to_bytes()),
    }
}

/// Knows one paired device: the client of `open_terminal`, which attaches with the key that this
/// home directory keeps for the daemon.
fn auth_manager() -> Result<AuthManager, String> {
    let identity = load_or_generate_canonical_attach_identity()?;
    let auth = AuthManager::new();
    let grant = uuid::Uuid::new_v4().to_string();
    auth.register_account_machine_capability(
        &grant,
        DevicePermission::Control,
        DeviceAccessScope::Machine,
        Some(identity.public_key),
        None,
    )
    .map_err(|err| format!("grant the client access: {err}"))?;
    auth.exchange_pairing_code_from(&grant, "relay-perf", None, None, None)
        .map_err(|err| format!("pair the client: {err}"))?;
    Ok(auth)
}

async fn daemon(args: &Args) -> Outcome {
    let relay = args.relay()?;
    let machine_id = args.text("machine-id")?.to_owned();
    let token = args.token()?;
    let ready_secs: u64 = args.number("ready-timeout-secs", 20)?;
    if !args.flag("advertise-ws-bridge") {
        // Read by the relay client at every control connect; set before the client starts.
        std::env::set_var("FERRYX_RELAY_WS_BRIDGE", "0");
    }

    let listener = std::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .and_then(|listener| listener.set_nonblocking(true).map(|()| listener))
        .map_err(|err| format!("cannot bind the synthetic gateway: {err}"))?;
    let gateway_addr = listener
        .local_addr()
        .map_err(|err| format!("synthetic gateway address: {err}"))?;
    let router = Router::new()
        .route("/api/v1/devices", get(devices))
        .route("/api/v1/capabilities", get(capabilities))
        .route("/api/v1/terminal/{terminal_id}", get(terminal))
        .with_state(Gateway {
            token: Arc::from(token.as_str()),
            body: Bytes::from(
                (0..BODY_BYTES)
                    .map(|i| (i % 251) as u8)
                    .collect::<Vec<u8>>(),
            ),
        });
    let serve = async move {
        axum::serve(
            tokio::net::TcpListener::from_std(listener)?,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    };
    let server = if args.flag("gateway-thread") {
        // A current-thread runtime on one named thread: all gateway work is charged to it.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name(GATEWAY_THREAD.to_owned())
            .spawn(move || {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .and_then(|runtime| runtime.block_on(serve));
                let _ = done_tx.send(result);
            })
            .map_err(|err| format!("cannot start the gateway thread: {err}"))?;
        tokio::spawn(async move {
            done_rx
                .await
                .unwrap_or_else(|_| Err(std::io::Error::other("gateway thread panicked")))
        })
    } else {
        tokio::spawn(serve)
    };

    let gateway = gateway_addr.to_string();
    let client = if args.flag("identity") {
        RelayClient::with_identity(relay.clone(), fresh_identity(machine_id), gateway)
            .with_enrollment_token(token)
            .with_home_relay(None)
    } else {
        RelayClient::with_gateway(relay.clone(), token, gateway).with_machine_id(machine_id)
    }
    .with_auth_manager(auth_manager()?);
    let runner = client.clone();
    let tunnel = tokio::spawn(async move { runner.run().await });

    let accepted = tokio::time::timeout(Duration::from_secs(ready_secs), async {
        let mut poll = tokio::time::interval(Duration::from_millis(50));
        while !client.control_channel_accepted() {
            poll.tick().await;
        }
    })
    .await;
    if accepted.is_err() {
        let reason = client
            .last_control_close_reason()
            .unwrap_or_else(|| "no close reason".to_owned());
        return Err(Failure::unreachable(format!(
            "{relay} did not accept the control channel within {ready_secs}s ({reason})"
        )));
    }
    println!("READY");
    let _ = std::io::stdout().flush();

    tokio::select! {
        result = server => Err(format!("synthetic gateway stopped: {result:?}").into()),
        result = tunnel => Err(format!("relay client stopped: {result:?}").into()),
        _ = tokio::signal::ctrl_c() => Ok(()),
    }
}

fn http_client() -> Result<reqwest::Client, String> {
    http_client_on(None)
}

/// A client whose connections leave from `source`, or from any address.
fn http_client_on(source: Option<IpAddr>) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .tcp_nodelay(true)
        .local_address(source)
        .build()
        .map_err(|err| format!("http client: {err}"))
}

async fn probe(args: &Args) -> Outcome {
    let relay = args.relay()?;
    wait_reachable(&http_client()?, &relay, args.number("timeout-secs", 15)?).await
}

/// Waits until `relay` answers its health check.
async fn wait_reachable(client: &reqwest::Client, relay: &str, secs: u64) -> Outcome {
    let url = format!("{relay}/healthz");
    let found = tokio::time::timeout(Duration::from_secs(secs), async {
        let mut poll = tokio::time::interval(Duration::from_millis(250));
        loop {
            poll.tick().await;
            let response = client
                .get(&url)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
            if response.is_ok_and(|response| response.status().is_success()) {
                return;
            }
        }
    })
    .await;
    match found {
        Ok(()) => {
            println!("relay reachable: {url}");
            Ok(())
        }
        Err(_) => Err(Failure::unreachable(format!(
            "{url} did not answer within {secs}s"
        ))),
    }
}

struct JsonLines(std::fs::File);

impl JsonLines {
    fn open(path: &str) -> Result<Self, String> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map(Self)
            .map_err(|err| format!("cannot open --out {path}: {err}"))
    }

    fn write(&mut self, value: &Value) -> Result<(), String> {
        writeln!(self.0, "{value}").map_err(|err| format!("cannot write a result line: {err}"))
    }
}

async fn fetch_capabilities(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    framing: &str,
) -> Result<(Duration, Duration, usize), String> {
    let started = Instant::now();
    let mut response = client
        .get(url)
        .bearer_auth(token)
        .header(FRAMING_HEADER, framing)
        .send()
        .await
        .map_err(|err| format!("GET {url}: {err}"))?;
    let status = response.status().as_u16();
    let mut ttfb = None;
    let mut bytes = 0usize;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| format!("GET {url} body: {err}"))?
    {
        ttfb.get_or_insert_with(|| started.elapsed());
        bytes += chunk.len();
    }
    let total = started.elapsed();
    if status != 200 || bytes != BODY_BYTES {
        return Err(format!(
            "GET {url}: status {status} with {bytes} body bytes, expected 200 with {BODY_BYTES}"
        ));
    }
    Ok((ttfb.unwrap_or(total), total, bytes))
}

async fn m1(args: &Args) -> Outcome {
    let relay = args.relay()?;
    let machine = args.text("machine-id")?;
    let token = args.token()?;
    let runs: usize = args.number("runs", 20)?;
    let gap_ms: u64 = args.number("gap-ms", 1500)?;
    let framing = args.text("framing")?.to_owned();
    if framing != "identity" && framing != "chunked" {
        return Err(format!("--framing must be identity or chunked, not {framing:?}").into());
    }
    let mut out = JsonLines::open(args.text("out")?)?;
    let url = format!("{relay}/host/{machine}/api/v1/capabilities");
    let client = http_client()?;

    // The relay validates the device token once and caches it; this unrecorded request keeps
    // that extra round trip out of the first measured run.
    fetch_capabilities(&client, &url, &token, &framing).await?;
    for run in 0..runs {
        // Idle gap: the summary takes the relay's idle RSS from the second before each run.
        tokio::time::sleep(Duration::from_millis(gap_ms)).await;
        let start_ms = now_ms();
        let (ttfb, total, bytes) = fetch_capabilities(&client, &url, &token, &framing).await?;
        out.write(&json!({
            "metric": "m1",
            "framing": framing,
            "run": run,
            "startMs": start_ms,
            "endMs": now_ms(),
            "bytes": bytes,
            "ttfbMs": millis(ttfb),
            "totalMs": millis(total),
        }))?;
    }
    Ok(())
}

/// One GET as the `truncated` mode sees it: status, serving connection, body bytes and how the
/// body ended (`None` when it ended cleanly).
async fn fetch_outcome(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    framing: &str,
) -> Result<(u16, String, usize, Option<String>), String> {
    let mut response = client
        .get(url)
        .bearer_auth(token)
        .header(FRAMING_HEADER, framing)
        .send()
        .await
        .map_err(|err| format!("GET {url}: {err}"))?;
    let status = response.status().as_u16();
    let conn = response
        .headers()
        .get(CONN_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut bytes = 0usize;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes += chunk.len(),
            Ok(None) => return Ok((status, conn, bytes, None)),
            Err(err) => return Ok((status, conn, bytes, Some(err.to_string()))),
        }
    }
}

async fn truncated(args: &Args) -> Outcome {
    let relay = args.relay()?;
    let machine = args.text("machine-id")?;
    let token = args.token()?;
    let mut out = JsonLines::open(args.text("out")?)?;
    let url = format!("{relay}/host/{machine}/api/v1/capabilities");
    let client = http_client()?;
    let warm = fetch_outcome(&client, &url, &token, "identity").await?;
    let cut = fetch_outcome(&client, &url, &token, "truncated").await?;
    let next = fetch_outcome(&client, &url, &token, "identity").await?;
    let aborted = cut.0 == 200 && cut.3.is_some() && cut.2 < BODY_BYTES;
    let fresh = !next.1.is_empty() && next.1 != cut.1;
    let whole = |outcome: &(u16, String, usize, Option<String>)| {
        outcome.0 == 200 && outcome.2 == BODY_BYTES && outcome.3.is_none()
    };
    out.write(&json!({
        "metric": "truncated",
        "warm": {"status": warm.0, "conn": warm.1, "bytes": warm.2, "error": warm.3},
        "truncated": {"status": cut.0, "conn": cut.1, "bytes": cut.2, "error": cut.3},
        "next": {"status": next.0, "conn": next.1, "bytes": next.2, "error": next.3},
        "truncatedReusedPooledChannel": cut.1 == warm.1,
        "bodyAborted": aborted,
        "nextOnFreshChannel": fresh,
    }))?;
    if !(whole(&warm) && aborted && fresh && whole(&next)) {
        return Err(format!(
            "truncated: expected a whole warm body, an aborted 200 and a whole next body on a fresh channel; got warm={warm:?} truncated={cut:?} next={next:?}"
        )
        .into());
    }
    Ok(())
}

type TerminalSocket = WebSocketStream<DuplexStream>;

/// Opens the machine's terminal through `relay` as a paired client does: an end-to-end session,
/// then the socket inside it. The harness daemon must run with the same home directory, whose
/// attach key stands for both ends.
async fn open_terminal(
    client: &reqwest::Client,
    relay: &str,
    machine: &str,
    token: &str,
) -> Result<TerminalSocket, String> {
    let session: Value = client
        .post(format!("{relay}/api/v1/attach/session?e2e=1"))
        .bearer_auth(token)
        .json(&json!({ "machineId": machine }))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| format!("attach session: {err}"))?
        .json()
        .await
        .map_err(|err| format!("attach session body: {err}"))?;
    let session = session["sessionId"]
        .as_str()
        .ok_or("attach session response has no session id")?;
    let keys = canonical_remote_dir().ok_or("there is no home directory for the attach key")?;
    let machine_key = load_or_generate_attach_identity(&keys)?.public_key;
    // The harness daemon is not enrolled with an account, so its epoch is empty.
    let secure = attach_relay_session(relay, session, machine, &machine_key, "", &keys)
        .await
        .map_err(|err| format!("attach to {machine} through {relay}: {err:#}"))?;
    let (local, tunnel) = tokio::io::duplex(256 * 1024);
    // Ends with the socket: either side closing ends the other.
    tokio::spawn(proxy_secure_to_gateway(secure, tunnel));
    let mut request = format!("ws://localhost/api/v1/terminal/{TERMINAL_ID}")
        .into_client_request()
        .map_err(|err| format!("terminal request: {err}"))?;
    let bearer = format!("Bearer {token}")
        .parse()
        .map_err(|_| "the token does not fit a header".to_owned())?;
    request.headers_mut().insert(AUTHORIZATION, bearer);
    let (socket, _) = tokio_tungstenite::client_async(request, local)
        .await
        .map_err(|err| format!("open the terminal of {machine} through {relay}: {err}"))?;
    Ok(socket)
}

/// What the client saw of one terminal stream.
struct StreamRun {
    start_ms: u64,
    end_ms: u64,
    elapsed: Duration,
    bytes: u64,
    messages: u64,
    rtts: Vec<f64>,
}

/// Runs one stream to its end while a probe is echoed every `probe_every`. Fails after `limit`,
/// or when a byte is missing.
async fn stream_terminal(
    socket: TerminalSocket,
    spec: StreamSpec,
    probe_every: Duration,
    limit: Duration,
) -> Result<StreamRun, String> {
    let (mut sink, mut stream) = socket.split();
    let spec = serde_json::to_string(&spec).map_err(|err| format!("encode the start: {err}"))?;
    let (start_ms, started) = (now_ms(), Instant::now());
    sink.send(ClientMessage::Text(format!("start {spec}").into()))
        .await
        .map_err(|err| format!("start: {err}"))?;
    let mut probe = tokio::time::interval(probe_every);
    probe.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let deadline = tokio::time::sleep(limit);
    tokio::pin!(deadline);
    let mut pending: HashMap<u64, Instant> = HashMap::new();
    let mut seq = 0u64;
    let mut rtts = Vec::new();
    let mut bytes = 0u64;
    let mut messages = 0u64;
    let announced = loop {
        tokio::select! {
            _ = &mut deadline => {
                return Err(format!("stream did not finish within {}s", limit.as_secs()));
            }
            _ = probe.tick() => {
                seq += 1;
                pending.insert(seq, Instant::now());
                sink.send(ClientMessage::Text(format!("p {seq}").into()))
                    .await
                    .map_err(|err| format!("probe: {err}"))?;
            }
            message = stream.next() => match message {
                Some(Ok(ClientMessage::Binary(data))) => {
                    bytes += data.len() as u64;
                    messages += 1;
                }
                Some(Ok(ClientMessage::Text(text))) => {
                    let text = text.as_str();
                    if let Some(echo) = text.strip_prefix("p ") {
                        if let Some(sent) = echo.parse().ok().and_then(|n: u64| pending.remove(&n)) {
                            rtts.push(millis(sent.elapsed()));
                        }
                    } else if let Some(total) = text.strip_prefix("done ") {
                        break total
                            .parse::<u64>()
                            .map_err(|_| format!("malformed done message {text:?}"))?;
                    }
                }
                Some(Ok(ClientMessage::Close(_))) | None => {
                    return Err("the bridge closed before the stream finished".into());
                }
                Some(Err(err)) => return Err(err.to_string()),
                _ => {}
            },
        }
    };
    let (end_ms, elapsed) = (now_ms(), started.elapsed());
    let _ = sink.send(ClientMessage::Close(None)).await;
    if announced != bytes {
        return Err(format!(
            "received {bytes} bytes, the gateway sent {announced}"
        ));
    }
    Ok(StreamRun {
        start_ms,
        end_ms,
        elapsed,
        bytes,
        messages,
        rtts,
    })
}

async fn m2(args: &Args) -> Outcome {
    let relay = args.relay()?;
    let machine = args.text("machine-id")?;
    let token = args.token()?;
    let runs: usize = args.number("runs", 20)?;
    let spec = StreamSpec {
        bytes_per_sec: args.number("bytes-per-sec", 2 * 1024 * 1024)?,
        msg_bytes: args.number("msg-bytes", 1024)?,
        secs: args.number("secs", 60)?,
        unpaced_bytes: None,
    };
    let probe_hz: u64 = args.number("probe-hz", 10)?;
    let gap_ms: u64 = args.number("gap-ms", 1500)?;
    if spec.msg_bytes == 0 || spec.bytes_per_sec == 0 || !(1..=1000).contains(&probe_hz) {
        return Err(
            "--msg-bytes and --bytes-per-sec must be positive and --probe-hz 1..=1000"
                .to_owned()
                .into(),
        );
    }
    let probe_every = Duration::from_millis(1000 / probe_hz);
    let limit = Duration::from_secs(spec.secs + 30);
    let mut out = JsonLines::open(args.text("out")?)?;
    let client = http_client()?;

    for run in 0..runs {
        tokio::time::sleep(Duration::from_millis(gap_ms)).await;
        let socket = open_terminal(&client, &relay, machine, &token)
            .await
            .map_err(|err| format!("m2 run {run}: {err}"))?;
        let stream = stream_terminal(socket, spec.clone(), probe_every, limit)
            .await
            .map_err(|err| format!("m2 run {run}: {err}"))?;
        out.write(&json!({
            "metric": "m2",
            "run": run,
            "startMs": stream.start_ms,
            "endMs": stream.end_ms,
            "bytes": stream.bytes,
            "messages": stream.messages,
            "rttMs": stream.rtts,
        }))?;
    }
    Ok(())
}

struct ProcSample {
    ms: u64,
    ticks: u64,
    rss_kib: u64,
    /// utime+stime of the daemon's [`GATEWAY_THREAD`] threads (daemon samples only).
    gateway_ticks: Option<u64>,
}

struct SocketSample {
    ms: u64,
    port: u64,
    bytes: u64,
}

fn sample_fields(path: &str) -> Result<Vec<Vec<u64>>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("cannot read samples {path}: {err}"))?;
    Ok(text
        .lines()
        .filter_map(|line| {
            line.split_whitespace()
                .map(|value| value.parse().ok())
                .collect::<Option<Vec<u64>>>()
        })
        .collect())
}

/// `<ms> <utime+stime ticks> <VmRSS KiB> [VmHWM KiB [gateway thread ticks]]` per line.
fn proc_samples(path: &str) -> Result<Vec<ProcSample>, String> {
    Ok(sample_fields(path)?
        .into_iter()
        .filter(|fields| fields.len() >= 3)
        .map(|fields| ProcSample {
            ms: fields[0],
            ticks: fields[1],
            rss_kib: fields[2],
            gateway_ticks: fields.get(4).copied(),
        })
        .collect())
}

/// `<ms> <local port> <bytes_acked> <bytes_received>` per socket per sample.
fn socket_samples(path: &str) -> Result<Vec<SocketSample>, String> {
    Ok(sample_fields(path)?
        .into_iter()
        .filter(|fields| fields.len() >= 4)
        .map(|fields| SocketSample {
            ms: fields[0],
            port: fields[1],
            bytes: fields[2] + fields[3],
        })
        .collect())
}

fn cpu_seconds(samples: &[ProcSample], start: u64, end: u64, clk_tck: f64) -> Option<f64> {
    let before = samples.iter().rev().find(|sample| sample.ms <= start)?;
    let after = samples.iter().find(|sample| sample.ms >= end)?;
    Some(after.ticks.saturating_sub(before.ticks) as f64 / clk_tck)
}

/// [`cpu_seconds`] of the gateway thread alone, over the same window samples.
fn gateway_cpu_seconds(samples: &[ProcSample], start: u64, end: u64, clk_tck: f64) -> Option<f64> {
    let before = samples.iter().rev().find(|sample| sample.ms <= start)?;
    let after = samples.iter().find(|sample| sample.ms >= end)?;
    Some(after.gateway_ticks?.saturating_sub(before.gateway_ticks?) as f64 / clk_tck)
}

fn rss_delta_kib(samples: &[ProcSample], start: u64, end: u64) -> Option<f64> {
    let idle: Vec<f64> = samples
        .iter()
        .filter(|sample| sample.ms < start && sample.ms + IDLE_WINDOW_MS >= start)
        .map(|sample| sample.rss_kib as f64)
        .collect();
    let idle = percentile(&idle, 0.5)?;
    let peak = samples
        .iter()
        .filter(|sample| sample.ms >= start && sample.ms <= end + SAMPLE_SLACK_MS)
        .map(|sample| sample.rss_kib)
        .max()?;
    Some(peak as f64 - idle)
}

/// TCP payload bytes (both directions) the daemon's relay sockets carried during the window. A
/// socket that already existed counts from its last value before the window.
fn socket_bytes(samples: &[SocketSample], start: u64, end: u64) -> u64 {
    let mut ports: HashMap<u64, (u64, Option<u64>)> = HashMap::new();
    for sample in samples {
        let entry = ports.entry(sample.port).or_insert((0, None));
        if sample.ms <= start {
            entry.0 = sample.bytes;
        } else if sample.ms <= end + SAMPLE_SLACK_MS {
            entry.1 = Some(entry.1.map_or(sample.bytes, |peak| peak.max(sample.bytes)));
        }
    }
    ports
        .values()
        .map(|(baseline, peak)| peak.map_or(0, |peak| peak.saturating_sub(*baseline)))
        .sum()
}

/// Nearest-rank percentile.
fn percentile(values: &[f64], quantile: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = ((quantile * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
    Some(sorted[rank - 1])
}

fn stats(values: &[f64]) -> Value {
    json!({
        "n": values.len(),
        "p50": percentile(values, 0.5),
        "p95": percentile(values, 0.95),
        "min": percentile(values, 0.0),
        "max": percentile(values, 1.0),
    })
}

fn field_u64(row: &Value, key: &str) -> Result<u64, String> {
    row[key]
        .as_u64()
        .ok_or_else(|| format!("client row without {key}: {row}"))
}

fn field_f64(row: &Value, key: &str) -> Result<f64, String> {
    row[key]
        .as_f64()
        .ok_or_else(|| format!("client row without {key}: {row}"))
}

fn read_meta(args: &Args) -> Result<Value, String> {
    let path = args.text("meta")?;
    let text =
        std::fs::read_to_string(path).map_err(|err| format!("cannot read --meta {path}: {err}"))?;
    serde_json::from_str(&text).map_err(|err| format!("malformed --meta {path}: {err}"))
}

fn summarize(args: &Args) -> Outcome {
    let label = args.text("label")?;
    let out = args.text("out")?;
    let client_path = args.text("client")?;
    let rows: Vec<Value> = std::fs::read_to_string(client_path)
        .map_err(|err| format!("cannot read --client {client_path}: {err}"))?
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .map_err(|err| format!("malformed client row {line:?}: {err}"))
        })
        .collect::<Result<_, _>>()?;
    let relay = proc_samples(args.text("relay-samples")?)?;
    let daemon = proc_samples(args.text("daemon-samples")?)?;
    let sockets = socket_samples(args.text("socket-samples")?)?;
    let relay_clk: f64 = args.number("relay-clk-tck", 100.0)?;
    let daemon_clk: f64 = args.number("daemon-clk-tck", 100.0)?;
    let m1_runs: usize = args.number("m1-runs", 20)?;
    let m2_runs: usize = args.number("m2-runs", 20)?;
    let meta = read_meta(args)?;

    let mut m1 = serde_json::Map::new();
    for framing in ["identity", "chunked"] {
        let runs: Vec<&Value> = rows
            .iter()
            .filter(|row| row["metric"] == "m1" && row["framing"] == framing)
            .collect();
        if runs.len() != m1_runs {
            return Err(format!(
                "m1 {framing}: {} runs recorded, expected {m1_runs}",
                runs.len()
            )
            .into());
        }
        let (mut ttfb, mut total, mut cpu, mut rss) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut per_run = Vec::new();
        for row in runs {
            let (start, end) = (field_u64(row, "startMs")?, field_u64(row, "endMs")?);
            let run_cpu = cpu_seconds(&relay, start, end, relay_clk).ok_or_else(|| {
                format!("relay samples do not cover m1 {framing} run {}", row["run"])
            })?;
            let run_rss = rss_delta_kib(&relay, start, end).ok_or_else(|| {
                format!("relay samples do not cover m1 {framing} run {}", row["run"])
            })?;
            ttfb.push(field_f64(row, "ttfbMs")?);
            total.push(field_f64(row, "totalMs")?);
            cpu.push(run_cpu);
            rss.push(run_rss);
            per_run.push(json!({
                "run": row["run"],
                "ttfbMs": row["ttfbMs"],
                "totalMs": row["totalMs"],
                "relayCpuS": run_cpu,
                "relayRssDeltaKib": run_rss,
            }));
        }
        m1.insert(
            framing.to_owned(),
            json!({
                "runs": per_run.len(),
                "bodyBytes": BODY_BYTES,
                "ttfbMs": stats(&ttfb),
                "totalMs": stats(&total),
                "relayCpuS": stats(&cpu),
                "relayRssDeltaKib": stats(&rss),
                "perRun": per_run,
            }),
        );
    }

    let runs: Vec<&Value> = rows.iter().filter(|row| row["metric"] == "m2").collect();
    if runs.len() != m2_runs {
        return Err(format!("m2: {} runs recorded, expected {m2_runs}", runs.len()).into());
    }
    let (mut relay_per_mib, mut daemon_per_mib, mut wan_per_mib, mut payload) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut gateway_per_mib, mut bridge_per_mib) = (Vec::new(), Vec::new());
    // Only a `--gateway-thread` daemon has a named gateway thread to charge.
    let split_gateway = meta["gatewayThread"].as_u64() == Some(1);
    let (mut rtts, mut run_p95) = (Vec::new(), Vec::new());
    let mut per_run = Vec::new();
    for row in runs {
        let (start, end) = (field_u64(row, "startMs")?, field_u64(row, "endMs")?);
        let mib = field_u64(row, "bytes")? as f64 / MIB;
        if mib <= 0.0 {
            return Err(format!("m2 run {} carried no payload", row["run"]).into());
        }
        let relay_cpu = cpu_seconds(&relay, start, end, relay_clk)
            .ok_or_else(|| format!("relay samples do not cover m2 run {}", row["run"]))?;
        let daemon_cpu = cpu_seconds(&daemon, start, end, daemon_clk)
            .ok_or_else(|| format!("daemon samples do not cover m2 run {}", row["run"]))?;
        let wan = socket_bytes(&sockets, start, end);
        let gateway_cpu = if split_gateway {
            let gateway_cpu = gateway_cpu_seconds(&daemon, start, end, daemon_clk)
                .ok_or_else(|| format!("no gateway thread samples for m2 run {}", row["run"]))?;
            gateway_per_mib.push(gateway_cpu / mib);
            bridge_per_mib.push((daemon_cpu - gateway_cpu) / mib);
            Some(gateway_cpu)
        } else {
            None
        };
        let run_rtts: Vec<f64> = row["rttMs"]
            .as_array()
            .map(|values| values.iter().filter_map(Value::as_f64).collect())
            .unwrap_or_default();
        let p95 = percentile(&run_rtts, 0.95)
            .ok_or_else(|| format!("m2 run {} has no RTT samples", row["run"]))?;
        relay_per_mib.push(relay_cpu / mib);
        daemon_per_mib.push(daemon_cpu / mib);
        wan_per_mib.push(wan as f64 / mib);
        payload.push(mib);
        run_p95.push(p95);
        per_run.push(json!({
            "run": row["run"],
            "payloadMib": mib,
            "relayCpuS": relay_cpu,
            "daemonCpuS": daemon_cpu,
            "gatewayCpuS": gateway_cpu,
            "wanBytes": wan,
            "rttMs": stats(&run_rtts),
        }));
        rtts.extend(run_rtts);
    }

    let document = json!({
        "label": label,
        "complete": true,
        "generatedAtMs": now_ms(),
        "meta": meta,
        "m1": m1,
        "m2": {
            "runs": per_run.len(),
            "payloadMib": stats(&payload),
            "relayCpuSPerMib": stats(&relay_per_mib),
            "rttMs": stats(&rtts),
            "runRttP95Ms": stats(&run_p95),
            "perRun": per_run,
        },
        "m6": {
            "daemonCpuSPerMib": stats(&daemon_per_mib),
            "wanBytesPerPayloadMib": stats(&wan_per_mib),
            // The daemon total split into the synthetic gateway thread and everything else (the
            // relay client and its bridge); present only with `--split-gateway`.
            "gatewayCpuSPerMib": split_gateway.then(|| stats(&gateway_per_mib)),
            "bridgeCpuSPerMib": split_gateway.then(|| stats(&bridge_per_mib)),
        },
    });
    write_document(out, &document)?;
    println!("{out}");
    Ok(())
}

/// Writes aside and renames, so a document at `out` is always a finished one.
fn write_document(out: &str, document: &Value) -> Result<(), String> {
    let partial = format!("{out}.partial");
    let pretty =
        serde_json::to_string_pretty(document).map_err(|err| format!("encode {out}: {err}"))?;
    std::fs::write(&partial, pretty + "\n")
        .map_err(|err| format!("cannot write {partial}: {err}"))?;
    std::fs::rename(&partial, out).map_err(|err| format!("cannot move {partial} to {out}: {err}"))
}
