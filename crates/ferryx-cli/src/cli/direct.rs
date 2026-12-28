//! `ferryx-cli direct status|probe|nat`: direct-path telemetry, a route-pinned latency probe and
//! this machine's NAT classification.
//!
//! `status` reads the daemon's live metrics (`DaemonRequest::DirectPathStatus`). `probe` runs in
//! this process against one paired host over exactly the route it names and never falls back:
//! `--route direct` without a direct path exits 3 with the reason instead of measuring the relay.
//! `--route relay` also splits the path: the client leg is timed against the relay's `/healthz`,
//! end to end with mux pings, and the relay to host leg is what remains.
//! `nat` asks two STUN servers from one UDP socket and classifies the mapping (D1.14).
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::paired_host::direct_connect::{connect_once, diagnose_nat, DirectAttempt};
use crate::paired_host::direct_metrics::percentiles;
use crate::paired_host::inventory::{CredentialLease, HostView};
use crate::paired_host::secure_http::{SecureHttpSession, CLIENT_BUILD, CLIENT_BUILD_HEADER};
use crate::remote::relay_mux::{MuxHandshakeError, RELAY_MUX_PROBE_SPACING};
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

pub const DIRECT_USAGE: &str = "expected `ferryx-cli direct <status [--json]|probe --machine <id> --route <relay|direct> [--samples <n>]|nat [--json]>`";

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_ROUTE_UNAVAILABLE: i32 = 3;
pub const EXIT_DAEMON_TOO_OLD: i32 = 4;
pub const EXIT_OTHER: i32 = 5;

const DEFAULT_SAMPLES: usize = 20;
const MAX_SAMPLES: usize = 1000;
const PROBE_PATH: &str = "/api/v1/capabilities";
const PROBE_RESPONSE_LIMIT: usize = 1024 * 1024;
/// How long the last mux ping of a relay probe may take to be answered.
const PONG_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProbeRoute {
    Relay,
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectCliCommand {
    Status {
        json: bool,
    },
    Probe {
        machine: String,
        route: ProbeRoute,
        samples: usize,
    },
    Nat {
        json: bool,
    },
}

/// Percentiles of one leg of the relay path, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct LegLatency {
    pub p50: f64,
    pub p95: f64,
}

/// The relay to host leg, which is not timed itself: end to end minus the client leg.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct DerivedLatency {
    pub p50: f64,
    pub p95: f64,
    pub derived: bool,
}

/// What `probe` prints on success.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProbeReport {
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub samples: usize,
    pub route: ProbeRoute,
    #[serde(rename = "clientRelayMs", skip_serializing_if = "Option::is_none")]
    pub client_relay_ms: Option<LegLatency>,
    #[serde(rename = "endToEndMs", skip_serializing_if = "Option::is_none")]
    pub end_to_end_ms: Option<LegLatency>,
    #[serde(rename = "relayHostMs", skip_serializing_if = "Option::is_none")]
    pub relay_host_ms: Option<DerivedLatency>,
}

impl ProbeReport {
    pub fn from_samples(route: ProbeRoute, samples_ms: &[f64]) -> Option<Self> {
        let (p50_ms, p95_ms) = percentiles(samples_ms)?;
        Some(Self {
            p50_ms,
            p95_ms,
            samples: samples_ms.len(),
            route,
            client_relay_ms: None,
            end_to_end_ms: None,
            relay_host_ms: None,
        })
    }

    /// Adds the legs of the relay path. A leg without samples is left out, and so is what would
    /// be derived from it.
    pub fn with_relay_legs(mut self, client_relay_ms: &[f64], end_to_end_ms: &[f64]) -> Self {
        let leg = |samples: &[f64]| {
            let (p50, p95) = percentiles(samples)?;
            Some(LegLatency { p50, p95 })
        };
        self.client_relay_ms = leg(client_relay_ms);
        self.end_to_end_ms = leg(end_to_end_ms);
        self.relay_host_ms = self
            .client_relay_ms
            .zip(self.end_to_end_ms)
            .map(|(client, total)| DerivedLatency {
                p50: (total.p50 - client.p50).max(0.0),
                p95: (total.p95 - client.p95).max(0.0),
                derived: true,
            });
        self
    }
}

/// What `probe` prints, with exit 3, when the named route cannot be measured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeFailure {
    pub reason: String,
    pub route: ProbeRoute,
    pub message: String,
}

fn failure(route: ProbeRoute, reason: &str, message: impl Into<String>) -> ProbeFailure {
    ProbeFailure {
        reason: reason.to_owned(),
        route,
        message: message.into(),
    }
}

pub fn parse_direct_cli(args: &[String]) -> Result<DirectCliCommand, String> {
    if args.get(1).is_none_or(|arg| arg != "direct") {
        return Err(DIRECT_USAGE.into());
    }
    let rest = args.get(3..).unwrap_or_default();
    match args.get(2).map(String::as_str) {
        Some("status") => match rest {
            [] => Ok(DirectCliCommand::Status { json: false }),
            [flag] if flag == "--json" => Ok(DirectCliCommand::Status { json: true }),
            _ => Err(format!("unknown direct status option\n{DIRECT_USAGE}")),
        },
        Some("nat") => match rest {
            [] => Ok(DirectCliCommand::Nat { json: false }),
            [flag] if flag == "--json" => Ok(DirectCliCommand::Nat { json: true }),
            _ => Err(format!("unknown direct nat option\n{DIRECT_USAGE}")),
        },
        Some("probe") => {
            let (mut machine, mut route, mut samples) = (None, None, None);
            let mut words = rest.iter();
            while let Some(flag) = words.next() {
                let value = words
                    .next()
                    .ok_or_else(|| format!("missing value for {flag}\n{DIRECT_USAGE}"))?;
                let slot_taken = match flag.as_str() {
                    "--machine" => machine.replace(value.clone()).is_some(),
                    "--route" => route
                        .replace(match value.as_str() {
                            "relay" => ProbeRoute::Relay,
                            "direct" => ProbeRoute::Direct,
                            other => {
                                return Err(format!(
                                    "--route must be relay or direct, not `{other}`"
                                ))
                            }
                        })
                        .is_some(),
                    "--samples" => samples
                        .replace(
                            value
                                .parse::<usize>()
                                .ok()
                                .filter(|count| (1..=MAX_SAMPLES).contains(count))
                                .ok_or_else(|| {
                                    format!("--samples must be an integer from 1 to {MAX_SAMPLES}")
                                })?,
                        )
                        .is_some(),
                    other => {
                        return Err(format!(
                            "unknown direct probe option `{other}`\n{DIRECT_USAGE}"
                        ))
                    }
                };
                if slot_taken {
                    return Err(format!("duplicate {flag}\n{DIRECT_USAGE}"));
                }
            }
            let machine = machine
                .filter(|machine: &String| !machine.trim().is_empty())
                .ok_or_else(|| format!("missing required --machine <id>\n{DIRECT_USAGE}"))?;
            let route = route.ok_or_else(|| {
                format!("missing required --route <relay|direct>\n{DIRECT_USAGE}")
            })?;
            Ok(DirectCliCommand::Probe {
                machine,
                route,
                samples: samples.unwrap_or(DEFAULT_SAMPLES),
            })
        }
        _ => Err(DIRECT_USAGE.into()),
    }
}

/// `status` and `nat` output: compact JSON with `--json`, indented otherwise.
pub fn format_report<T: Serialize>(report: &T, json: bool) -> String {
    let rendered = if json {
        serde_json::to_string(report)
    } else {
        serde_json::to_string_pretty(report)
    };
    rendered.unwrap_or_else(|error| {
        serde_json::json!({ "reason": "encode_failed", "message": error.to_string() }).to_string()
    })
}

/// The printed refusal and exit code for a failed `status` read.
fn status_failure(error: &IpcError) -> (String, i32) {
    let (reason, code) = match error.code {
        IpcErrorCode::DaemonUpgradeRequired => ("daemon_too_old", EXIT_DAEMON_TOO_OLD),
        IpcErrorCode::DaemonAccessDenied => ("daemon_access_denied", EXIT_OTHER),
        IpcErrorCode::HostUnavailable => ("daemon_unavailable", EXIT_OTHER),
        _ => ("daemon_error", EXIT_OTHER),
    };
    (
        serde_json::json!({ "reason": reason, "message": error.message }).to_string(),
        code,
    )
}

/// The printed line and exit code of a finished probe.
pub fn probe_outcome(result: &Result<ProbeReport, ProbeFailure>) -> (String, i32) {
    let (rendered, code) = match result {
        Ok(report) => (serde_json::to_string(report), EXIT_OK),
        Err(failure) => (serde_json::to_string(failure), EXIT_ROUTE_UNAVAILABLE),
    };
    (rendered.unwrap_or_default(), code)
}

fn probe_http() -> Result<reqwest::Client, ProbeFailure> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| failure(ProbeRoute::Relay, "client_unavailable", error.to_string()))
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

async fn open_relay_session(
    http: &reqwest::Client,
    host: &HostView,
    lease: &CredentialLease,
    bearer: &str,
) -> Result<SecureHttpSession, ProbeFailure> {
    let attach = lease.attach().ok_or_else(|| {
        failure(
            ProbeRoute::Relay,
            "no_e2e_attach",
            "this host was paired without an end-to-end attach key",
        )
    })?;
    // No host id and no published origins: the relay is the only candidate, so the session can
    // never be served by a direct or LAN path.
    SecureHttpSession::establish(
        http,
        None,
        &host.relay_origin,
        bearer,
        &host.machine_id,
        attach,
        &[],
    )
    .await
    .map_err(|error| failure(ProbeRoute::Relay, "relay_unavailable", error.code))
}

async fn probe_relay(
    http: &reqwest::Client,
    host: &HostView,
    lease: &CredentialLease,
    bearer: &str,
    samples: usize,
) -> Result<ProbeReport, ProbeFailure> {
    let headers = [
        ("Authorization", format!("Bearer {bearer}")),
        (CLIENT_BUILD_HEADER, CLIENT_BUILD.to_owned()),
    ];
    let mut session = open_relay_session(http, host, lease, bearer).await?;
    let mut rtts = Vec::with_capacity(samples);
    for index in 0..samples {
        let started = Instant::now();
        let (response, reusable) = session
            .request("GET", PROBE_PATH, &headers, None, PROBE_RESPONSE_LIMIT)
            .await
            .map_err(|(error, _)| failure(ProbeRoute::Relay, "relay_request_failed", error.code))?;
        if !(200..300).contains(&response.status) {
            return Err(failure(
                ProbeRoute::Relay,
                "http_status",
                format!("capabilities answered {}", response.status),
            ));
        }
        rtts.push(elapsed_ms(started));
        if !reusable && index + 1 < samples {
            session = open_relay_session(http, host, lease, bearer).await?;
        }
    }
    let report = ProbeReport::from_samples(ProbeRoute::Relay, &rtts)
        .ok_or_else(|| failure(ProbeRoute::Relay, "no_samples", "no sample was taken"))?;
    let healthz = format!(
        "{}/healthz",
        crate::remote::relay_client::live_relay_url(&host.relay_origin).trim_end_matches('/')
    );
    let client_relay = time_relay_healthz(http, &healthz, samples).await?;
    let session = open_relay_session(http, host, lease, bearer).await?;
    let end_to_end = time_end_to_end(session, samples).await?;
    Ok(report.with_relay_legs(&client_relay, &end_to_end))
}

/// Round trips to the relay alone, on the connection that a first, untimed request opened.
async fn time_relay_healthz(
    http: &reqwest::Client,
    url: &str,
    samples: usize,
) -> Result<Vec<f64>, ProbeFailure> {
    let unavailable =
        |error: reqwest::Error| failure(ProbeRoute::Relay, "relay_unavailable", error.to_string());
    let mut rtts = Vec::with_capacity(samples);
    for index in 0..=samples {
        let started = Instant::now();
        let response = http
            .get(url)
            .header(CLIENT_BUILD_HEADER, CLIENT_BUILD)
            .send()
            .await
            .map_err(unavailable)?;
        let status = response.status();
        response.bytes().await.map_err(unavailable)?;
        if !status.is_success() {
            return Err(failure(
                ProbeRoute::Relay,
                "http_status",
                format!("relay healthz answered {status}"),
            ));
        }
        if index > 0 {
            rtts.push(elapsed_ms(started));
        }
    }
    Ok(rtts)
}

/// Round trips to the host, as pings on a mux over the relay. A host too old to multiplex yields
/// none.
async fn time_end_to_end(
    session: SecureHttpSession,
    samples: usize,
) -> Result<Vec<f64>, ProbeFailure> {
    let mux = match session.into_mux().await {
        Ok(mux) => mux,
        Err(MuxHandshakeError::Unsupported) => return Ok(Vec::new()),
        Err(MuxHandshakeError::Transport(error)) => {
            return Err(failure(
                ProbeRoute::Relay,
                "relay_unavailable",
                error.to_string(),
            ))
        }
    };
    let limit = RELAY_MUX_PROBE_SPACING * samples as u32 + PONG_GRACE;
    let rtts = mux.measure_rtt(samples, limit).await;
    mux.mark_dead();
    if rtts.is_empty() {
        return Err(failure(
            ProbeRoute::Relay,
            "no_samples",
            "the host answered no ping",
        ));
    }
    Ok(rtts.iter().map(|rtt| rtt.as_secs_f64() * 1000.0).collect())
}

/// Measures over one fresh direct negotiation. `attempt` is `None` when no host key is pinned or
/// attested, which is reported as `untrusted`; every failure ends the probe.
pub async fn probe_direct(
    http: &reqwest::Client,
    attempt: Option<DirectAttempt>,
    bearer: &str,
    samples: usize,
) -> Result<ProbeReport, ProbeFailure> {
    let attempt = attempt.ok_or_else(|| {
        failure(
            ProbeRoute::Direct,
            "untrusted",
            "no direct-trust key is pinned or attested for this host",
        )
    })?;
    let (origin, guard) = connect_once(http, &attempt)
        .await
        .map_err(|(reason, message)| failure(ProbeRoute::Direct, reason.as_str(), message))?;
    let measured = sample_direct(http, &format!("{origin}{PROBE_PATH}"), bearer, samples).await;
    // The probe exits right after this returns: close and flush now, or the host keeps this
    // session's slot until the QUIC idle timeout and the next probe gets 429.
    guard.shutdown().await;
    ProbeReport::from_samples(ProbeRoute::Direct, &measured?)
        .ok_or_else(|| failure(ProbeRoute::Direct, "no_samples", "no sample was taken"))
}

async fn sample_direct(
    http: &reqwest::Client,
    url: &str,
    bearer: &str,
    samples: usize,
) -> Result<Vec<f64>, ProbeFailure> {
    let mut rtts = Vec::with_capacity(samples);
    for _ in 0..samples {
        let started = Instant::now();
        let response = http
            .get(url)
            .bearer_auth(bearer)
            .header(CLIENT_BUILD_HEADER, CLIENT_BUILD)
            .send()
            .await
            .map_err(|error| failure(ProbeRoute::Direct, "transport", error.to_string()))?;
        let status = response.status();
        response
            .bytes()
            .await
            .map_err(|error| failure(ProbeRoute::Direct, "transport", error.to_string()))?;
        if !status.is_success() {
            return Err(failure(
                ProbeRoute::Direct,
                "http_status",
                format!("capabilities answered {status}"),
            ));
        }
        rtts.push(elapsed_ms(started));
    }
    Ok(rtts)
}

async fn probe(
    machine: &str,
    route: ProbeRoute,
    samples: usize,
) -> Result<ProbeReport, ProbeFailure> {
    let dir = crate::remote::auth::canonical_identity_dir()
        .map_err(|error| failure(route, "no_identity", error))?;
    let service = crate::paired_host::service::PairedHostService::open(dir.clone());
    let host = service
        .list()
        .await
        .map_err(|error| failure(route, "inventory_unavailable", error.message))?
        .into_iter()
        .find(|host| {
            host.machine_id == machine || host.host_id == machine || host.display_label == machine
        })
        .ok_or_else(|| {
            failure(
                route,
                "unknown_machine",
                format!("no paired host named {machine}"),
            )
        })?;
    let (host, lease) = service
        .capture_operation(host.host_id, host.generation)
        .await
        .map_err(|error| failure(route, "host_unavailable", error.message))?;
    let bearer = lease
        .token()
        .map_err(|_| {
            failure(
                route,
                "stale_credential",
                "the paired host credential was superseded",
            )
        })?
        .to_owned();
    let http = probe_http().map_err(|error| ProbeFailure { route, ..error })?;
    match route {
        ProbeRoute::Relay => probe_relay(&http, &host, &lease, &bearer, samples).await,
        ProbeRoute::Direct => {
            let tunnel = crate::paired_host::direct_client::HostTunnel::of(&host, &lease, &bearer);
            let attempt =
                crate::paired_host::direct_client::load_attempt(dir, &host, bearer.clone(), tunnel)
                    .await;
            probe_direct(&http, attempt, &bearer, samples).await
        }
    }
}

pub fn run_direct_cli(args: &[String]) -> i32 {
    let (stripped, daemon_wait) = match crate::cli::extract_daemon_wait_args(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_USAGE;
        }
    };
    let command = match parse_direct_cli(&stripped) {
        Ok(command) => command,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_USAGE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            println!(
                "{}",
                serde_json::json!({ "reason": "runtime_unavailable", "message": error.to_string() })
            );
            return EXIT_OTHER;
        }
    };
    let (output, code) = match command {
        DirectCliCommand::Status { json } => {
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            match runtime.block_on(client.direct_path_status()) {
                Ok(status) => (format_report(&status, json), EXIT_OK),
                Err(error) => status_failure(&error),
            }
        }
        DirectCliCommand::Probe {
            machine,
            route,
            samples,
        } => probe_outcome(&runtime.block_on(probe(&machine, route, samples))),
        DirectCliCommand::Nat { json } => match runtime.block_on(diagnose_nat()) {
            Ok(diagnosis) => (format_report(&diagnosis, json), EXIT_OK),
            Err(message) => (
                serde_json::json!({ "reason": "stun_unresolved", "message": message }).to_string(),
                EXIT_OTHER,
            ),
        },
    };
    println!("{output}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired_host::direct_metrics::{
        DirectPathStatusResponse, DirectPeerStatus, DirectSide,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn cli_direct_status_formats_json() {
        let empty: serde_json::Value =
            serde_json::from_str(&format_report(&DirectPathStatusResponse::default(), true))
                .unwrap();
        assert_eq!(empty, serde_json::json!({ "peers": [] }));

        let status = DirectPathStatusResponse {
            peers: vec![DirectPeerStatus {
                peer_id: "m-2".into(),
                side: DirectSide::Host,
                attempts: 4,
                successes: 3,
                failures: [("capacity".to_owned(), 1)].into_iter().collect(),
                ..Default::default()
            }],
        };
        for json in [true, false] {
            let printed = format_report(&status, json);
            assert_eq!(
                printed.contains('\n'),
                !json,
                "--json is one line, the default is indented"
            );
            let parsed: serde_json::Value = serde_json::from_str(&printed).unwrap();
            assert_eq!(parsed["peers"][0]["peerId"], "m-2");
            assert_eq!(parsed["peers"][0]["side"], "host");
            assert_eq!(parsed["peers"][0]["failures"]["capacity"], 1);
            assert!(parsed["peers"][0].get("route").is_none());
        }

        let (old, code) = status_failure(&IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "Malformed request",
        ));
        assert_eq!(code, EXIT_DAEMON_TOO_OLD);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&old).unwrap()["reason"],
            "daemon_too_old"
        );
        let (_, code) = status_failure(&IpcError::new(IpcErrorCode::HostUnavailable, "no daemon"));
        assert_eq!(code, EXIT_OTHER);
    }

    #[test]
    fn probe_reports_percentiles_from_samples() {
        let samples: Vec<f64> = (1..=100).rev().map(f64::from).collect();
        let report = ProbeReport::from_samples(ProbeRoute::Relay, &samples).unwrap();
        assert_eq!(
            (report.p50_ms, report.p95_ms, report.samples),
            (50.0, 95.0, 100)
        );
        let (printed, code) = probe_outcome(&Ok(report));
        assert_eq!(code, EXIT_OK);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&printed).unwrap(),
            serde_json::json!({ "p50_ms": 50.0, "p95_ms": 95.0, "samples": 100, "route": "relay" })
        );
        let single = ProbeReport::from_samples(ProbeRoute::Direct, &[7.5]).unwrap();
        assert_eq!((single.p50_ms, single.p95_ms), (7.5, 7.5));
        assert!(ProbeReport::from_samples(ProbeRoute::Relay, &[]).is_none());
    }

    #[test]
    fn relay_host_leg_is_end_to_end_minus_the_client_leg() {
        let report = ProbeReport::from_samples(ProbeRoute::Relay, &[90.0]).unwrap();
        let near = report.clone().with_relay_legs(&[20.0, 22.0], &[60.0, 66.0]);
        // 30 ms more each way between the relay and the host.
        let far = report
            .clone()
            .with_relay_legs(&[20.0, 22.0], &[120.0, 126.0]);
        assert_eq!(far.client_relay_ms, near.client_relay_ms);
        assert_eq!(
            serde_json::to_value(&far).unwrap(),
            serde_json::json!({
                "p50_ms": 90.0,
                "p95_ms": 90.0,
                "samples": 1,
                "route": "relay",
                "clientRelayMs": { "p50": 20.0, "p95": 22.0 },
                "endToEndMs": { "p50": 120.0, "p95": 126.0 },
                "relayHostMs": { "p50": 100.0, "p95": 104.0, "derived": true },
            })
        );
        assert_eq!(near.relay_host_ms.map(|leg| leg.p50), Some(40.0));

        let floored = report.clone().with_relay_legs(&[50.0], &[40.0]);
        assert_eq!(floored.relay_host_ms.map(|leg| leg.p50), Some(0.0));

        // A host that cannot multiplex has no end to end pings, so nothing is derived.
        let old_host = report.with_relay_legs(&[20.0], &[]);
        assert!(old_host.client_relay_ms.is_some());
        assert_eq!(
            (old_host.end_to_end_ms, old_host.relay_host_ms),
            (None, None)
        );
    }

    #[tokio::test]
    async fn client_leg_samples_share_one_already_open_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/healthz", listener.local_addr().unwrap());
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let mut connection = 0;
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                connection += 1;
                let seen_tx = seen_tx.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while let Ok(n @ 1..) = socket.read(&mut buf).await {
                        request.extend_from_slice(&buf[..n]);
                        if request.ends_with(b"\r\n\r\n") {
                            request.clear();
                            seen_tx.send(connection).unwrap();
                            socket
                                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                                .await
                                .unwrap();
                        }
                    }
                });
            }
        });

        let rtts = time_relay_healthz(&probe_http().unwrap(), &url, 3)
            .await
            .unwrap();

        assert_eq!(rtts.len(), 3);
        let requests: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
        assert_eq!(
            requests, [1; 4],
            "a warm-up and three samples, one connection"
        );
        server.abort();
    }

    #[tokio::test]
    async fn an_unreachable_relay_exits_3_with_a_reason() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/healthz", listener.local_addr().unwrap());
        drop(listener);

        let refused = time_relay_healthz(&probe_http().unwrap(), &url, 3)
            .await
            .unwrap_err();

        let (printed, code) = probe_outcome(&Err(refused));
        assert_eq!(code, EXIT_ROUTE_UNAVAILABLE);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&printed).unwrap()["reason"],
            "relay_unavailable"
        );
    }

    #[tokio::test]
    async fn probe_direct_without_path_exits_3() {
        let http = reqwest::Client::new();
        let result = probe_direct(&http, None, "bearer", 5).await;
        let (printed, code) = probe_outcome(&result);
        assert_eq!(code, EXIT_ROUTE_UNAVAILABLE);
        let parsed: serde_json::Value = serde_json::from_str(&printed).unwrap();
        assert_eq!(parsed["reason"], "untrusted");
        assert_eq!(parsed["route"], "direct");
        assert!(
            parsed.get("p50_ms").is_none(),
            "a direct probe without a path never reports relay samples"
        );
    }

    #[test]
    fn direct_cli_parses_status_and_probe_and_refuses_the_rest() {
        assert_eq!(
            parse_direct_cli(&argv(&["ferryx-cli", "direct", "status"])),
            Ok(DirectCliCommand::Status { json: false })
        );
        assert_eq!(
            parse_direct_cli(&argv(&["ferryx-cli", "direct", "status", "--json"])),
            Ok(DirectCliCommand::Status { json: true })
        );
        assert_eq!(
            parse_direct_cli(&argv(&[
                "ferryx-cli",
                "direct",
                "probe",
                "--route",
                "direct",
                "--machine",
                "m-1"
            ])),
            Ok(DirectCliCommand::Probe {
                machine: "m-1".into(),
                route: ProbeRoute::Direct,
                samples: DEFAULT_SAMPLES
            })
        );
        assert_eq!(
            parse_direct_cli(&argv(&[
                "ferryx-cli",
                "direct",
                "probe",
                "--machine",
                "m-1",
                "--route",
                "relay",
                "--samples",
                "200"
            ])),
            Ok(DirectCliCommand::Probe {
                machine: "m-1".into(),
                route: ProbeRoute::Relay,
                samples: 200
            })
        );
        assert_eq!(
            parse_direct_cli(&argv(&["ferryx-cli", "direct", "nat"])),
            Ok(DirectCliCommand::Nat { json: false })
        );
        assert_eq!(
            parse_direct_cli(&argv(&["ferryx-cli", "direct", "nat", "--json"])),
            Ok(DirectCliCommand::Nat { json: true })
        );
        for bad in [
            &["ferryx-cli", "direct"][..],
            &["ferryx-cli", "direct", "nat", "--machine"],
            &["ferryx-cli", "direct", "nope"],
            &["ferryx-cli", "direct", "status", "--bogus"],
            &["ferryx-cli", "direct", "probe", "--machine", "m-1"],
            &["ferryx-cli", "direct", "probe", "--route", "relay"],
            &[
                "ferryx-cli",
                "direct",
                "probe",
                "--machine",
                "m-1",
                "--route",
                "auto",
            ],
            &[
                "ferryx-cli",
                "direct",
                "probe",
                "--machine",
                "m-1",
                "--route",
                "relay",
                "--samples",
                "0",
            ],
            &[
                "ferryx-cli",
                "direct",
                "probe",
                "--machine",
                "m-1",
                "--route",
                "relay",
                "--samples",
            ],
            &[
                "ferryx-cli",
                "direct",
                "probe",
                "--machine",
                "a",
                "--machine",
                "b",
                "--route",
                "relay",
            ],
            &[
                "ferryx-cli",
                "direct",
                "probe",
                "--machine",
                " ",
                "--route",
                "relay",
            ],
        ] {
            assert!(
                parse_direct_cli(&argv(bad)).is_err(),
                "expected a usage error for {bad:?}"
            );
        }
        assert_eq!(
            run_direct_cli(&argv(&["ferryx-cli", "direct", "probe"])),
            EXIT_USAGE
        );
    }
}
